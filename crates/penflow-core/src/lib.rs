//! Penflow capture + encode + inject engine.
//!
//! See `ARCHITECTURE.md` and `docs/redesign-0.3.md` §3–4 for routes and the
//! media worker; `docs/history/HANDOFF.md` §3.3 / §4.4b / §4.5 has the
//! hardware findings that shaped the Windows hot path.
//!
//! Top-level surface: [`Engine`] / [`EngineBuilder`] for capture+encode,
//! [`inject`] for pen/touch injection. The penflow-server crate owns the
//! tokio session loop that wires these together to the transport.

pub mod error;

#[cfg(windows)]
pub mod capture;
#[cfg(windows)]
pub mod color;
#[cfg(windows)]
pub mod cursor_blit;
#[cfg(windows)]
pub mod d3d11;
#[cfg(windows)]
pub mod display_config;
#[cfg(windows)]
pub mod encoder;
#[cfg(windows)]
pub mod monitors;
#[cfg(windows)]
pub mod route;
#[cfg(windows)]
pub mod sdr_white_level;
#[cfg(windows)]
pub mod sysinfo;
#[cfg(windows)]
pub mod tonemap_blit;
#[cfg(windows)]
pub mod win;
#[cfg(windows)]
pub mod worker;

pub mod inject;
pub mod packet_queue;
#[cfg(windows)]
pub mod pipeline;

pub use error::{EngineError, EngineResult};

#[doc(hidden)]
#[cfg(test)]
pub mod test_lock {
    //! DXGI Output Duplication is a process-wide singleton (per output).
    //! Tests that hold DDA (capture/dxgi, pipeline, lib::engine_round_trip)
    //! must serialise on this mutex or they race and the second one to start
    //! gets `E_INVALIDARG` from `DuplicateOutput1`.
    use std::sync::Mutex;
    pub static DDA_LOCK: Mutex<()> = Mutex::new(());
}

#[cfg(windows)]
use std::sync::Arc;
#[cfg(windows)]
use std::time::{Duration, Instant};

#[cfg(windows)]
use crate::capture::Capturer;
#[cfg(windows)]
use crate::color::ColorConverter;
#[cfg(windows)]
use crate::d3d11::{create_dxgi_factory, D3d11Context};
#[cfg(windows)]
use crate::encoder::{
    mf::MfBackend, Codec, EncodedPacket, EncoderBackend, PixelFormat, SessionConfig,
};
#[cfg(windows)]
use crate::monitors::MonitorInfo;
#[cfg(windows)]
use crate::packet_queue::PacketQueue;
#[cfg(windows)]
use crate::pipeline::{Pipeline, PipelineConfig};
#[cfg(windows)]
use crate::route::{Candidate, Facts, Placement};
#[cfg(windows)]
use crate::worker::{StartRequest, WorkerEngine};

/// Public engine handle. Owns the pipeline thread and exposes the encoded-
/// packet queue, IDR request signal, and telemetry counters. Construct via
/// [`Engine::list_monitors`] + [`Engine::builder`].
#[cfg(windows)]
pub struct Engine {
    monitor: MonitorInfo,
    /// Size of the encoded frames. Equals the monitor's desktop size,
    /// except on a display rotated by 90 / 270 degrees: frames come in the
    /// display mode's unrotated orientation.
    frame_size: (u32, u32),
    /// `DXGI_MODE_ROTATION` of the frames relative to the desktop (1 =
    /// upright). Not always the output's rotation: some drivers (e.g.
    /// the IddCx virtual display) deliver rotated desktops upright.
    frame_rotation: u32,
    codec: Codec,
    /// The route in use, for logs and the UI.
    route: String,
    backend: Option<Backend>,
}

/// Where the capture/encode pipeline runs.
#[cfg(windows)]
enum Backend {
    Local(Pipeline),
    Worker(WorkerEngine),
}

#[cfg(windows)]
impl Engine {
    /// Enumerate every output on every adapter — what the GUI shows in its
    /// monitor picker. Cheap (one DXGI factory walk); call once per GUI
    /// refresh.
    pub fn list_monitors() -> EngineResult<Vec<MonitorInfo>> {
        let factory = create_dxgi_factory()?;
        monitors::enumerate(&factory)
    }

    /// Start an [`EngineBuilder`] for the chosen monitor. Build with
    /// `.codec()` / `.bitrate_bps()` / `.fps()` / `.acquire_timeout()` /
    /// `.start()`.
    pub fn builder(monitor: MonitorInfo) -> EngineBuilder {
        EngineBuilder {
            monitor,
            codecs: vec![Codec::Hevc],
            bitrate_bps: 50_000_000,
            fps: 60,
            // One-frame budget at 60 fps. The acquire_timeout doubles as
            // the pipeline's idle-state tick rate (when DDA times out we
            // encode the keepalive and loop back), which directly drives
            // the **decoder feed rate** on the Android side.
            //
            // The MovinkPad Pro 14's Adreno 720 is spec'd for 4K @ 60 fps
            // HEVC decode (~480 MP/s). At 2880×1800 (5 MP/frame) that's
            // a sustained ceiling around 90 fps. Earlier we ran with an
            // 8 ms timeout (125 fps tick → ~625 MP/s decode load) and the
            // decoder visibly fell behind when idle: callbacks queued on
            // its handler thread and `decodedNs` lagged 10-15 ms past
            // actual decode-finish, inflating `dec_us` to 24 ms. 16 ms
            // keeps the steady-state idle feed at 60 fps where the
            // decoder is comfortable, with the encoder-event drain still
            // bounded by `submit_frame`'s post-`ProcessInput`
            // `wait_for_need_input` (one tick-independent ~3-5 ms hop).
            //
            // design.md §6.1 / HANDOFF §2.3 #2 specified "re-encode the
            // last captured frame at the configured fps" — *configured*
            // fps, not "as fast as the pipeline can spin".
            acquire_timeout: Duration::from_millis(16),
            packet_queue_capacity: 2,
            pts_epoch: None,
            with_worker: true,
        }
    }

    /// The encoded-packet queue — server pops, transport sends. The queue
    /// drops oldest packets on overflow (capacity defaults to 8; freshness
    /// wins for live video).
    pub fn packet_queue(&self) -> Arc<PacketQueue<EncodedPacket>> {
        match self
            .backend
            .as_ref()
            .expect("backend live for engine lifetime")
        {
            Backend::Local(p) => p.packet_queue(),
            Backend::Worker(w) => w.packet_queue(),
        }
    }

    /// Request an IDR on the next encoded frame. Used on initial connect or
    /// when the Android client signals decoder recovery (`MSG_REQUEST_IDR`).
    pub fn request_idr(&self) {
        match self.backend.as_ref() {
            Some(Backend::Local(p)) => p.request_idr(),
            Some(Backend::Worker(w)) => w.request_idr(),
            None => {}
        }
    }

    /// How many times the loop fell back to encoding the keepalive texture
    /// because DDA timed out. A handful is normal (idle desktop); spikes
    /// past ~fps×3 indicate a capture-side problem.
    pub fn keepalive_uses(&self) -> u64 {
        match self.backend.as_ref() {
            Some(Backend::Local(p)) => p.keepalive_uses(),
            _ => 0,
        }
    }

    /// Why the capture/encode thread stopped by itself (e.g. desktop
    /// duplication lost for good, encoder error). `None` while healthy.
    /// Once set, the packet queue is closed.
    pub fn failure(&self) -> Option<String> {
        match self.backend.as_ref() {
            Some(Backend::Local(p)) => p.failure(),
            Some(Backend::Worker(w)) => w.failure(),
            None => None,
        }
    }

    /// The monitor that was selected for capture.
    pub fn monitor(&self) -> &MonitorInfo {
        &self.monitor
    }

    /// The codec of the encoded video: the first of the builder's codecs
    /// that worked.
    pub fn codec(&self) -> Codec {
        self.codec
    }

    /// The capture method, GPU and codec in use, e.g.
    /// `desktop duplication on NVIDIA GeForce RTX 5070, Hevc`.
    pub fn route(&self) -> &str {
        &self.route
    }

    /// Width and height of the encoded video.
    pub fn frame_size(&self) -> (u32, u32) {
        self.frame_size
    }

    /// How the encoded video is rotated relative to the desktop, in
    /// degrees (0, 90, 180, 270). The tablet shows the video as is, so
    /// pen coordinates must be rotated by this, not by the output's
    /// rotation.
    pub fn frame_rotation_degrees(&self) -> u32 {
        match self.frame_rotation {
            2 => 90,
            3 => 180,
            4 => 270,
            _ => 0,
        }
    }

    /// Stop the pipeline and join its thread. Ignores already-stopped state.
    pub fn stop(mut self) -> EngineResult<()> {
        match self.backend.take() {
            Some(Backend::Local(p)) => p.stop(),
            Some(Backend::Worker(w)) => {
                w.stop();
                Ok(())
            }
            None => Ok(()),
        }
    }
}

#[cfg(windows)]
pub struct EngineBuilder {
    monitor: MonitorInfo,
    /// In order of preference.
    codecs: Vec<Codec>,
    bitrate_bps: u32,
    fps: u32,
    acquire_timeout: Duration,
    packet_queue_capacity: usize,
    /// Anchor for per-frame `pts_ns` stamping. If `None`, the pipeline
    /// uses its own `Instant::now()` at startup — fine for tests, wrong
    /// for the server (the session's TimeSync replies use a different
    /// epoch and the Android HUD's translated PTS is then off by the
    /// VDD/engine-init delay; see `PipelineConfig::pts_epoch`).
    pts_epoch: Option<Instant>,
    /// May routes run in the media worker process?
    with_worker: bool,
}

#[cfg(windows)]
impl EngineBuilder {
    /// Only routes in this process (the media worker itself uses this).
    pub fn in_process_only(mut self) -> Self {
        self.with_worker = false;
        self
    }

    pub fn codec(mut self, c: Codec) -> Self {
        self.codecs = vec![c];
        self
    }

    /// Codecs to try, best first (e.g. HEVC, then H.264 if the tablet
    /// decodes both). Empty means HEVC.
    pub fn codecs(mut self, c: Vec<Codec>) -> Self {
        self.codecs = if c.is_empty() { vec![Codec::Hevc] } else { c };
        self
    }

    pub fn bitrate_bps(mut self, b: u32) -> Self {
        self.bitrate_bps = b;
        self
    }

    pub fn fps(mut self, f: u32) -> Self {
        self.fps = f;
        self
    }

    pub fn acquire_timeout(mut self, d: Duration) -> Self {
        self.acquire_timeout = d;
        self
    }

    pub fn packet_queue_capacity(mut self, n: usize) -> Self {
        self.packet_queue_capacity = n;
        self
    }

    /// Set the epoch for the per-frame `pts_ns` stamp. The session passes
    /// its own `session_start` here so PC-side PTS and the TimeSync t2/t3
    /// replies share a clock; without this, the Android HUD's translated
    /// PTS lands seconds in the past and `displayedNs - ptsInAndroidNs`
    /// reads several seconds.
    pub fn pts_epoch(mut self, e: Instant) -> Self {
        self.pts_epoch = Some(e);
        self
    }

    /// Build and start the engine on the first route that works.
    ///
    /// The routes come from [`route::candidates`]; each is tried with each
    /// codec in turn, and counts as working once its pipeline has encoded
    /// a frame. One log line per try, so a bug report shows every route
    /// and why it failed.
    pub fn start(self) -> EngineResult<Engine> {
        // Process-wide DPI awareness so DXGI output dimensions are physical
        // pixels, not DIPs (on a 4K monitor at 150% scaling DXGI would
        // report 2560x1440 and the encoder would lose half the pixels).
        // A host that already set this returns an error, which we ignore.
        let _ = unsafe {
            windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
                windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            )
        };

        let factory = create_dxgi_factory()?;
        // Re-enumerate after DPI awareness so the monitor's reported
        // dimensions reflect physical pixels for the encoder config.
        let monitor = monitors::enumerate(&factory)?
            .into_iter()
            .find(|m| {
                m.adapter_luid == self.monitor.adapter_luid
                    && m.device_name == self.monitor.device_name
            })
            .unwrap_or(self.monitor.clone());
        if monitor.width == 0 || monitor.height == 0 {
            return Err(EngineError::AdapterHasNoOutputs {
                name: monitor.adapter_name.clone(),
                luid: monitor.adapter_luid,
            });
        }

        let facts = Facts::gather(&factory, &monitor);
        eprintln!("[route] {}", facts.describe());
        // "SDR content brightness" (Windows HDR settings): SDR content on
        // an HDR desktop is placed at scRGB values above 1.0, which the
        // tonemap shader divides back down. 1.0 when HDR is off.
        let scrgb_sdr_scale =
            crate::sdr_white_level::query_sdr_white_level_scale(&monitor.device_name)
                .unwrap_or(1.0);

        let mut tried = Vec::new();
        for candidate in route::candidates(&facts, route::forced_method(), self.with_worker) {
            if let Placement::Worker(_) = candidate.placement {
                // The worker tries the codecs itself.
                let n = tried.len() + 1;
                let started = Instant::now();
                match self.try_worker(&monitor, &candidate) {
                    Ok(engine) => {
                        eprintln!(
                            "[route] try {n}: {candidate} -> ok, {:?}, first frame in {} ms",
                            engine.codec,
                            started.elapsed().as_millis()
                        );
                        return Ok(engine);
                    }
                    Err(e) => {
                        eprintln!("[route] try {n}: {candidate} -> failed: {e}");
                        tried.push(format!("{n}) {candidate}: {e}"));
                    }
                }
                continue;
            }
            for &codec in &self.codecs {
                let n = tried.len() + 1;
                let started = Instant::now();
                match self.try_route(
                    &factory,
                    &monitor,
                    &facts,
                    &candidate,
                    codec,
                    scrgb_sdr_scale,
                ) {
                    Ok(engine) => {
                        eprintln!(
                            "[route] try {n}: {candidate}, {codec:?} -> ok, first frame in {} ms",
                            started.elapsed().as_millis()
                        );
                        return Ok(engine);
                    }
                    Err((stage, e)) => {
                        eprintln!("[route] try {n}: {candidate}, {codec:?} -> {stage} failed: {e}");
                        tried.push(format!("{n}) {candidate}, {codec:?}: {stage}: {e}"));
                        // The capture failed: another codec won't help.
                        if stage == Stage::Capture {
                            break;
                        }
                    }
                }
            }
        }
        Err(EngineError::NoRoute {
            display: monitor.device_name.clone(),
            tried: tried.join("; "),
        })
    }

    fn try_route(
        &self,
        factory: &windows::Win32::Graphics::Dxgi::IDXGIFactory6,
        monitor: &MonitorInfo,
        facts: &Facts,
        candidate: &Candidate,
        codec: Codec,
        scrgb_sdr_scale: f32,
    ) -> Result<Engine, (Stage, EngineError)> {
        let capture = |e| (Stage::Capture, e);
        let encode = |e| (Stage::Encode, e);
        let adapter = route::adapter_by_luid(factory, candidate.gpu.luid).map_err(capture)?;
        let ctx = D3d11Context::create_on_adapter(adapter).map_err(capture)?;
        let capturer = Capturer::open(&ctx, monitor.clone(), candidate.method, facts.setup_key())
            .map_err(capture)?;
        // Size everything by the frames the capturer really delivers. On a
        // rotated display those are in the mode's unrotated orientation,
        // not the desktop rectangle's.
        let frame_mode = capturer.frame_mode();
        let (width, height) = (frame_mode.width, frame_mode.height);
        let converter = ColorConverter::new(&ctx, width, height, self.fps).map_err(encode)?;
        let session = MfBackend::new()
            .and_then(|b| {
                b.make_session(
                    &ctx,
                    SessionConfig {
                        width,
                        height,
                        fps: self.fps,
                        bitrate_bps: self.bitrate_bps,
                        codec,
                        input_format: PixelFormat::Nv12,
                    },
                )
            })
            .map_err(encode)?;
        let pipeline = Pipeline::start(
            ctx,
            capturer,
            converter,
            session,
            PipelineConfig {
                width,
                height,
                fps: self.fps,
                acquire_timeout: self.acquire_timeout,
                packet_queue_capacity: self.packet_queue_capacity,
                pts_epoch: self.pts_epoch.unwrap_or_else(Instant::now),
                scrgb_sdr_scale,
            },
        )
        .map_err(encode)?;
        // Dropping the pipeline on failure stops its thread.
        pipeline
            .wait_first_packet(FIRST_PACKET_TIMEOUT)
            .map_err(|e| (Stage::Run, e))?;
        Ok(Engine {
            monitor: monitor.clone(),
            frame_size: (width, height),
            frame_rotation: frame_mode.rotation,
            codec,
            route: format!("{candidate}, {codec:?}"),
            backend: Some(Backend::Local(pipeline)),
        })
    }

    fn try_worker(&self, monitor: &MonitorInfo, candidate: &Candidate) -> EngineResult<Engine> {
        let Placement::Worker(pref) = candidate.placement else {
            unreachable!("try_worker on an in-process route");
        };
        let exe = worker::worker_exe()
            .ok_or_else(|| EngineError::Worker(format!("{} not found", worker::WORKER_EXE)))?;
        let request = StartRequest {
            display: monitor.device_name.clone(),
            codecs: self.codecs.clone(),
            bitrate_bps: self.bitrate_bps,
            fps: self.fps,
            since_epoch: self.pts_epoch.map_or(Duration::ZERO, |e| e.elapsed()),
        };
        let (worker, started) =
            WorkerEngine::spawn(&exe, pref, &request, self.packet_queue_capacity)?;
        Ok(Engine {
            monitor: monitor.clone(),
            frame_size: started.frame_size,
            frame_rotation: match started.rotation_degrees {
                90 => 2,
                180 => 3,
                270 => 4,
                _ => 1,
            },
            codec: started.codec,
            route: format!("{} in the media worker ({pref})", started.route),
            backend: Some(Backend::Worker(worker)),
        })
    }
}

/// How long a route has to deliver its first encoded frame. Duplication's
/// first frame usually comes at once, an idle display's keepalive frame
/// after one acquire timeout; encoders take tens of milliseconds to warm
/// up.
#[cfg(windows)]
const FIRST_PACKET_TIMEOUT: Duration = Duration::from_secs(3);

/// Where a route failed.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Capture,
    Encode,
    Run,
}

#[cfg(windows)]
impl std::fmt::Display for Stage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Capture => "capture",
            Self::Encode => "encoder",
            Self::Run => "first frame",
        })
    }
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    #[test]
    #[ignore = "requires real D3D11 + NVENC; GitHub windows-latest VM has no GPU"]
    fn engine_round_trip() {
        use super::*;
        let _g = crate::test_lock::DDA_LOCK.lock().unwrap();
        let mons = Engine::list_monitors().expect("list_monitors");
        let mon = mons
            .into_iter()
            .find(|m| m.attached_to_desktop && !m.adapter_is_software)
            .expect("attached output");
        let engine = Engine::builder(mon)
            .codec(Codec::Hevc)
            .bitrate_bps(5_000_000)
            .fps(60)
            .acquire_timeout(Duration::from_millis(50))
            .packet_queue_capacity(16)
            .start()
            .expect("engine start");
        engine.request_idr();
        let q = engine.packet_queue();
        let mut packets = 0;
        let mut keyframes = 0;
        let deadline = std::time::Instant::now() + Duration::from_millis(700);
        while std::time::Instant::now() < deadline {
            if let Some(pkt) = q.pop_timeout(Duration::from_millis(100)) {
                packets += 1;
                if pkt.is_keyframe {
                    keyframes += 1;
                }
                if packets >= 3 && keyframes >= 1 {
                    break;
                }
            }
        }
        engine.stop().expect("engine stop");
        assert!(packets >= 1, "engine produced zero packets in 700ms");
        assert!(keyframes >= 1, "no keyframe even after request_idr");
    }
}
