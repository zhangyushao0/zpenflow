//! One Penflow session: handshake + frame pump + input dispatch.
//!
//! Lifecycle (design.md §9):
//!
//! 1. `transport.accept().await` — block until the Android client connects.
//! 2. Read `MSG_HELLO_ANDROID` — record device caps, log them.
//! 3. Start the engine; wait for the first keyframe.
//! 4. Extract VPS+SPS+PPS from the keyframe → send `MSG_HELLO_PC` +
//!    `MSG_VIDEO_CONFIG` (csd-0).
//! 5. Spawn three tasks:
//!    - `frame_pump` — pulls `EncodedPacket`s off `engine.packet_queue()`
//!      and writes them as `MSG_VIDEO_FRAME`.
//!    - `read_loop` — decodes inbound frames and dispatches them to the
//!      pen / touch injectors / time-sync responder / IDR-request hook.
//!    - `telemetry_pump` — every second, sends a `MSG_TELEMETRY` so the
//!      Android HUD has a heartbeat.
//! 6. `select!` until any task ends or `Session::stop()` is called; tear
//!    down cleanly.

use std::collections::VecDeque;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::Mutex;

use penflow_core::encoder::{Codec, EncodedPacket};
use penflow_core::inject::coords::AffineTransform;
use penflow_core::inject::win_ink::InputInjector;
use penflow_core::inject::{PenSample, TouchPoint, TouchState};
use penflow_core::monitors::MonitorInfo;
use penflow_core::Engine;
use penflow_protocol::{
    encode_frame, extract_h264_nals, extract_hevc_nals, read_frame, write_frame, ClientConfig,
    HelloAndroid, HelloPc, PenEvent, Telemetry, TimeSyncReq, TimeSyncResp, TouchEvent, VideoFrame,
    CLIENT_CFG_FLAG_HUD, CLIENT_CFG_FLAG_SCREEN_OFF, CLIENT_PROTOCOL_REAL_LEAVE, CODEC_H264,
    CODEC_HEVC, FRAME_FLAG_EXTENDED, FRAME_FLAG_KEYFRAME, MSG_ANDROID_GOODBYE, MSG_CLIENT_CONFIG,
    MSG_HELLO_ANDROID, MSG_HELLO_PC, MSG_PC_GOODBYE, MSG_PEN_EVENT, MSG_REQUEST_IDR, MSG_TELEMETRY,
    MSG_TIME_SYNC_REQ, MSG_TIME_SYNC_RESP, MSG_TOUCH_EVENT, MSG_VIDEO_CONFIG, MSG_VIDEO_FRAME,
};
use penflow_transport::{Transport, TransportStream};

#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::leave_filter::LeaveFilter;
use crate::trace::{TraceHeader, TraceWriter};

use crate::vdd::{
    force_monitor_mode, snapshot_attached_monitor_keys, wait_for_virtual_monitor, VddController,
    VddError,
};

/// Session-level errors. Most fan-in from the engine, transport, or protocol;
/// the variants below capture the few cases where the orchestrator wants to
/// surface a more specific message.
#[derive(Debug, Error)]
pub enum SessionError {
    /// Engine startup or runtime failed.
    #[error("engine error: {0}")]
    Engine(#[from] penflow_core::EngineError),

    /// Underlying transport / protocol I/O failed.
    #[error("protocol error: {0}")]
    Protocol(#[from] penflow_protocol::ProtocolError),

    /// Catch-all for transport-level I/O.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// The Android client sent a message we weren't expecting at handshake.
    #[error("expected MSG_HELLO_ANDROID, got 0x{0:02x}")]
    UnexpectedHandshakeMessage(u8),

    /// Waited for the engine's first keyframe but never received one.
    #[error("engine produced no keyframe within {0:?}")]
    NoKeyframe(Duration),

    /// VDD lifecycle (enable / disable / wait-for-DXGI) failed.
    #[error("VDD lifecycle: {0}")]
    Vdd(#[from] VddError),

    /// Starting capture + encode failed. `detail` is the configuration
    /// that was attempted, so a bug report shows what failed and with what.
    #[error("could not start video [{detail}]: {source}")]
    EngineStart {
        /// Resolution, rate, codec, monitor and adapter attempted.
        detail: String,
        /// The engine error (names the failing API where known).
        #[source]
        source: penflow_core::EngineError,
    },

    /// The capture/encode thread stopped mid-session; the video is gone.
    #[error("video capture/encode stopped: {0}")]
    EngineStopped(String),
}

/// What [`Session::run`] sends to its caller through the event channel.
#[derive(Clone, Debug)]
pub enum SessionEvent {
    /// Transport connection was accepted; handshake about to start.
    Connecting {
        /// Human-readable peer identifier (e.g. `adb:127.0.0.1:1234`).
        peer: String,
    },
    /// Handshake completed; streaming is live.
    Connected {
        /// Human-readable peer identifier.
        peer: String,
        /// Android-side display width reported in `HELLO_ANDROID`.
        device_width: u16,
        /// Android-side display height reported in `HELLO_ANDROID`.
        device_height: u16,
    },
    /// Clean disconnect from the client (`MSG_ANDROID_GOODBYE` or EOF).
    Disconnected,
    /// Recoverable error — the read or write loop ended unexpectedly. The
    /// caller can re-run the session.
    Errored(String),
}

/// Configuration for one session.
#[derive(Debug)]
pub struct SessionConfig {
    /// Monitor to capture when not using VDD. When `vdd` is `Some`, the
    /// session enables the virtual driver after the Android handshake and
    /// captures the resulting virtual monitor instead — this field is the
    /// fallback for `vdd: None`.
    pub monitor: MonitorInfo,
    /// Encoder codec.
    pub codec: Codec,
    /// Encoder bitrate.
    pub bitrate_bps: u32,
    /// Encoder frame rate.
    pub fps: u32,
    /// Optional periodic IDR cadence. This is a transport/decoder recovery
    /// guard: if the Android hardware decoder corrupts one reference frame,
    /// the next IDR bounds how long the corruption can propagate.
    pub idr_interval: Option<Duration>,
    /// Optional motion-recovery trigger. When a non-IDR packet exceeds this
    /// many coded bytes, request an IDR for the next frame. Useful for USB AOA
    /// on Qualcomm where corruption is triggered by large motion P-frames.
    pub motion_idr_threshold_bytes: Option<usize>,
    /// Minimum interval between motion-triggered IDR requests.
    pub motion_idr_min_interval: Duration,
    /// Optional Virtual Display Driver controller. When set, the session
    /// calls `enable()` after the handshake completes and captures the
    /// virtual monitor that appears; on disconnect (or panic / Drop) the
    /// `disable()` is called to remove the virtual monitor from idle
    /// desktop. Discovered by `VddController::detect()` at process startup.
    pub vdd: Option<VddController>,
    /// Desired `(width, height)` for the VDD monitor. After Windows attaches
    /// the virtual output via `SDC_TOPOLOGY_EXTEND`, the session compares
    /// the actual mode DXGI reports against this target and — if they
    /// disagree — calls `force_monitor_mode` to override the saved
    /// topology. Required because `vdd_settings.xml` controls what the
    /// driver publishes via EDID, but Windows replays the *last saved*
    /// extend topology (which can be a stale resolution) under
    /// `SDC_VIRTUAL_MODE_AWARE` virtual scaling — so refresh rate
    /// follows the new xml while resolution stays pinned. `None` skips the
    /// override (legacy behaviour).
    pub vdd_target_resolution: Option<(u32, u32)>,
    /// Whether the Android HUD overlay should be enabled. Forwarded to
    /// the client via `MSG_CLIENT_CONFIG` immediately after the handshake.
    pub hud_enabled: bool,
    /// Screen-off mode (Duplicate topology only — `service.rs` enforces).
    /// Skips engine + video pumps; only input dispatch runs.
    pub screen_off: bool,
    /// Drop inbound `MSG_TOUCH_EVENT` frames before they reach the
    /// injector. Pen samples are unaffected.
    pub disable_touch: bool,
    /// Pen-button bindings to apply on the per-session injector. Default
    /// is the engine's `PenButtonProfile::default()` (Ctrl/Shift/E). The
    /// GUI converts user-edited `settings::PenBindings` to this struct
    /// in `service.rs::build_session_config` so the saved bindings
    /// actually reach the synthetic-pointer layer (issue #6).
    pub pen_profile: penflow_core::inject::binding::PenButtonProfile,
    /// Builds the per-session input injector. `None` = the production
    /// Win32 injector. Tests and headless runs pass a factory that wraps a
    /// `RecordingSink`, so a whole session can run without touching the
    /// live desktop.
    pub injector_factory: Option<InjectorFactory>,
    /// Record every inbound client frame to this JSON-lines file (see
    /// [`crate::trace`]). The GUI fills it from `PENFLOW_INPUT_TRACE`.
    pub input_trace: Option<PathBuf>,
}

/// Factory for the per-session [`InputInjector`].
#[derive(Clone)]
pub struct InjectorFactory(
    /// The constructor.
    pub Arc<dyn Fn() -> penflow_core::EngineResult<InputInjector> + Send + Sync>,
);

impl std::fmt::Debug for InjectorFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InjectorFactory(..)")
    }
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            // Caller MUST overwrite `monitor` — there's no sensible default.
            monitor: MonitorInfo {
                adapter_index: 0,
                adapter_luid: 0,
                adapter_name: String::new(),
                adapter_vendor_id: 0,
                adapter_device_id: 0,
                adapter_is_software: false,
                output_index_within_adapter: 0,
                device_name: String::new(),
                width: 0,
                height: 0,
                desktop_coords: (0, 0, 0, 0),
                rotation: 1,
                attached_to_desktop: false,
                looks_virtual: false,
            },
            // HEVC default. Earlier research suggested H.264 because
            // moonlight-android #1471 documents HEVC issues on Snapdragon
            // 8s Gen 3 — but the actual fix was selecting the
            // `.low_latency` decoder variant explicitly (which works
            // for BOTH avc and hevc on this silicon, contrary to the
            // initial assumption that only AVC had one). HEVC +
            // c2.qti.hevc.decoder.low_latency measured ~7-9 ms steady
            // on the dev rig; H.264 + ConstrainedBaseline +
            // c2.qti.avc.decoder.low_latency measured ~15 ms steady
            // because NVENC's H.264 SPS still inflates max_num_ref_frames
            // and Adreno's AVC LL path honours that, expanding the DPB.
            // HEVC's low-latency component handles its own SPS more
            // cleanly. H.264 is kept as `Codec::H264` for clients that
            // need it (e.g. older devices without HEVC decode).
            codec: Codec::Hevc,
            bitrate_bps: 50_000_000,
            // 120 fps to match the MovinkPad Pro 14's 120 Hz panel and the
            // VDD config's 120 Hz mode (tools/vdd/vdd_settings.xml). Going
            // 60 here means the panel renders the same frame twice and
            // perceived smoothness drops by half. NVENC HEVC P1 ULL on
            // RTX 5070 handles 120 fps × 2880×1800 well within budget
            // (~3 ms encode at 60, scales sub-linearly).
            fps: 120,
            idr_interval: None,
            motion_idr_threshold_bytes: None,
            motion_idr_min_interval: Duration::from_millis(250),
            vdd: None,
            vdd_target_resolution: None,
            hud_enabled: true,
            screen_off: false,
            disable_touch: false,
            pen_profile: penflow_core::inject::binding::PenButtonProfile::default(),
            injector_factory: None,
            input_trace: None,
        }
    }
}

/// Runtime counters; the telemetry pump samples this each tick. `dropped`
/// is read from `queue.stats()` directly (it's the authoritative source) so
/// we only track frames-out + queue depth + a rolling encode-cost ring here.
///
/// The encode-cost ring is bounded at `ENCODE_RING_CAPACITY` samples so
/// per-second p99 is computed over a stable window regardless of frame rate.
/// `StdMutex` (not `tokio::sync::Mutex`) because the writer is a sync call
/// from the blocking-style `frame_pump` and contention is one-per-frame.
#[derive(Default)]
struct Stats {
    frames: AtomicU32,
    /// Frames `frame_pump` skipped while waiting for a keyframe after the
    /// queue dropped frames. Reported as dropped in the telemetry.
    frames_skipped: AtomicU32,
    queue_depth: AtomicU32,
    encode_us_ring: StdMutex<VecDeque<u32>>,
}

const ENCODE_RING_CAPACITY: usize = 256;

/// How often `frame_pump` repeats its IDR request while it waits for a
/// keyframe after dropped frames.
const RESYNC_IDR_RETRY: Duration = Duration::from_millis(500);

impl Stats {
    fn record_encode_us(&self, us: u32) {
        let mut ring = self.encode_us_ring.lock().expect("encode ring poisoned");
        if ring.len() == ENCODE_RING_CAPACITY {
            ring.pop_front();
        }
        ring.push_back(us);
    }

    /// `(avg, p99)` over the current ring contents. `(0, 0)` if empty.
    fn encode_us_summary(&self) -> (u32, u32) {
        let ring = self.encode_us_ring.lock().expect("encode ring poisoned");
        if ring.is_empty() {
            return (0, 0);
        }
        let sum: u64 = ring.iter().map(|v| *v as u64).sum();
        let avg = (sum / ring.len() as u64) as u32;
        let mut sorted: Vec<u32> = ring.iter().copied().collect();
        sorted.sort_unstable();
        let idx = ((sorted.len() - 1) as f64 * 0.99) as usize;
        (avg, sorted[idx])
    }
}

/// One Penflow session. `run()` blocks for the lifetime of the connection.
pub struct Session {
    cfg: SessionConfig,
}

impl Session {
    /// Create the session orchestrator. Doesn't open the transport yet —
    /// that happens in [`run`].
    pub fn new(cfg: SessionConfig) -> Self {
        Self { cfg }
    }

    fn make_injector(&self) -> Result<InputInjector, SessionError> {
        Ok(match &self.cfg.injector_factory {
            Some(f) => (f.0)()?,
            None => InputInjector::new()?,
        })
    }

    /// Open the input trace if one was requested. Failure only logs.
    fn open_trace(
        &self,
        android: &HelloAndroid,
        target: (i32, i32, u32, u32, u32),
        vscreen: (i32, i32, u32, u32),
    ) -> Option<TraceWriter> {
        let path = self.cfg.input_trace.as_ref()?;
        let header = TraceHeader {
            tablet: (android.display_width, android.display_height),
            target,
            vscreen,
        };
        match TraceWriter::create(path, header) {
            Ok(w) => {
                eprintln!("[session] recording input trace to {}", path.display());
                Some(w)
            }
            Err(e) => {
                eprintln!(
                    "[session] cannot create input trace {}: {e}",
                    path.display()
                );
                None
            }
        }
    }

    /// Run one session: open the engine, accept the transport stream, do the
    /// handshake, pump frames + dispatch input until the client disconnects.
    ///
    /// `events` (optional) receives lifecycle notifications. The function
    /// returns after the connection ends or `stop` flag is set.
    ///
    /// `finish` (optional) — when the caller sends on the matching
    /// `Sender`, the session wraps up cleanly (read loop aborts,
    /// [`MSG_PC_GOODBYE`] written). `finish = None` means the session
    /// runs until Android disconnects.
    pub async fn run(
        mut self,
        transport: Arc<dyn Transport>,
        events: Option<tokio::sync::mpsc::Sender<SessionEvent>>,
        finish: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> Result<(), SessionError> {
        if self.cfg.screen_off {
            return self.run_screen_off(transport, events, finish).await;
        }

        let session_start = Instant::now();

        // 1. Accept the transport FIRST. Engine startup happens after the
        //    handshake — otherwise the pipeline runs while we wait for
        //    Android, the queue (capacity 8, drop-oldest) silently evicts
        //    the encoder's natural first-frame IDR, and `wait_for_keyframe`
        //    times out waiting for the next IDR (10s away at GOP=600).
        let stream = transport.accept().await?;
        let TransportStream {
            mut reader,
            mut writer,
            peer_label,
        } = stream;

        if let Some(tx) = &events {
            let _ = tx
                .send(SessionEvent::Connecting {
                    peer: peer_label.clone(),
                })
                .await;
        }

        // 2. Handshake: read HELLO_ANDROID.
        let (msg_id, payload) = read_frame(&mut reader).await?;
        if msg_id != MSG_HELLO_ANDROID {
            return Err(SessionError::UnexpectedHandshakeMessage(msg_id));
        }
        let android = HelloAndroid::decode(&payload)?;
        eprintln!(
            "[session] HELLO_ANDROID from {}: {}x{} pen_max_pressure={} caps=0b{:08b}",
            peer_label,
            android.display_width,
            android.display_height,
            android.pen_max_pressure,
            android.codec_caps
        );

        // 3. Enable the Virtual Display Driver if we have one. Otherwise
        //    fall through to capturing whatever monitor the operator
        //    configured.
        //
        //    Order matters: enable VDD AFTER HELLO_ANDROID (so the
        //    virtual monitor only exists while a client is actually
        //    connected — design.md §16 / HANDOFF §4.6) and BEFORE engine
        //    startup (the engine builder enumerates monitors and creates
        //    its D3D11 context; the new VDD output must be visible to
        //    DXGI by then).
        let capture_monitor = if let Some(vdd) = self.cfg.vdd.as_mut() {
            eprintln!(
                "[session] enabling VDD device '{}' ({})",
                vdd.friendly_name(),
                vdd.instance_id()
            );
            let baseline_attached = snapshot_attached_monitor_keys()?;
            vdd.enable()?;
            // Windows + the VDD driver itself can take a couple of seconds
            // to publish the new monitor through DXGI on a cold start (it
            // re-reads vdd_settings.xml, calls IddCxMonitorArrival, and
            // DisplayConfig attaches the new target to the desktop). 15 s is
            // generous; if we hit this we genuinely have a driver/topology
            // problem.
            let instance_id = vdd.instance_id().to_string();
            let mut virt = wait_for_virtual_monitor(
                Duration::from_secs(15),
                Some(&instance_id),
                Some(&baseline_attached),
            )
            .await?;
            eprintln!(
                "[session] virtual monitor up: {} {}x{} on {} (adapter LUID 0x{:016x})",
                virt.device_name, virt.width, virt.height, virt.adapter_name, virt.adapter_luid
            );

            // Saved-topology override. SDC_TOPOLOGY_EXTEND replayed the
            // last saved extend topology, which may pin a stale resolution
            // (different from what vdd_settings.xml just published).
            // Symptom on the dev rig: refresh-rate xml changes apply,
            // resolution xml changes don't. Force the desired mode via
            // ChangeDisplaySettingsExW(CDS_UPDATEREGISTRY) so subsequent
            // enables read the correct mode from the saved topology too.
            if let Some((target_w, target_h)) = self.cfg.vdd_target_resolution {
                if virt.width as u32 != target_w || virt.height as u32 != target_h {
                    eprintln!(
                        "[session] VDD resolution mismatch — actual {}x{}, target {}x{}; forcing via ChangeDisplaySettingsEx",
                        virt.width, virt.height, target_w, target_h
                    );
                    if let Err(e) =
                        force_monitor_mode(&virt.device_name, target_w, target_h, self.cfg.fps)
                    {
                        eprintln!(
                            "[session] force_monitor_mode failed: {e} — continuing at {}x{}",
                            virt.width, virt.height
                        );
                    } else {
                        // Re-poll DXGI for the now-applied dims so the engine
                        // sees the right size. Reuse the same baseline /
                        // instance filter; the monitor is still attached, we
                        // just want refreshed width/height.
                        match wait_for_virtual_monitor(
                            Duration::from_secs(3),
                            Some(&instance_id),
                            Some(&baseline_attached),
                        )
                        .await
                        {
                            Ok(refreshed) => {
                                eprintln!(
                                    "[session] VDD resolution forced: {} {}x{}",
                                    refreshed.device_name, refreshed.width, refreshed.height
                                );
                                virt = refreshed;
                            }
                            Err(e) => eprintln!(
                                "[session] re-poll after force_monitor_mode failed: {e} — proceeding with stale dims {}x{}",
                                virt.width, virt.height
                            ),
                        }
                    }
                }
            }

            // Cross-adapter check: NVIDIA exposes the RTX 5070 as multiple
            // logical DXGI adapters (one with desktop outputs + NVENC,
            // one or two more for compute/encode-only). When VDD enables
            // its IDDCx output can land on any of those — and if it lands
            // on a non-NVENC sibling, the NVIDIA HEVC Encoder MFT rejects
            // textures from that device with HRESULT 0xC00D6D76 ("D3D
            // device does not support this input type"). Surface this up
            // front rather than letting submit_frame fail mysteriously.
            let factory = penflow_core::d3d11::create_dxgi_factory()?;
            let high_perf: windows::Win32::Graphics::Dxgi::IDXGIAdapter1 = unsafe {
                factory
                    .EnumAdapterByGpuPreference(
                        0,
                        windows::Win32::Graphics::Dxgi::DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
                    )
                    .map_err(|e| std::io::Error::other(format!("{e:?}")))?
            };
            let hp_desc = unsafe {
                high_perf
                    .GetDesc1()
                    .map_err(|e| std::io::Error::other(format!("{e:?}")))?
            };
            let hp_luid = ((hp_desc.AdapterLuid.HighPart as i64) << 32)
                | (hp_desc.AdapterLuid.LowPart as i64);
            eprintln!(
                "[session] high-perf adapter LUID 0x{:016x} (where NVENC lives)",
                hp_luid
            );
            if hp_luid != virt.adapter_luid {
                eprintln!(
                    "[session] WARNING: VDD output is on a different DXGI adapter than the\n\
                     [session]          high-performance NVENC adapter. The NVIDIA HEVC encoder\n\
                     [session]          MFT will reject the input texture (HRESULT 0xC00D6D76).\n\
                     [session]          This is design.md §6.1's known cross-adapter case —\n\
                     [session]          v1.0 doesn't yet have a shared-texture path."
                );
            }

            // SetDisplayConfig(EXTEND) returns synchronously, but DXGI can
            // take a short moment to settle the new desktop output. The
            // engine re-enumerates below; this small pause avoids racing that
            // refresh on freshly-attached VDD outputs.
            tokio::time::sleep(Duration::from_millis(500)).await;
            virt
        } else {
            self.cfg.monitor.clone()
        };

        // 4. NOW start the engine. HEVC's first encoded frame is necessarily
        //    an IDR (no reference frames available), so we don't need an
        //    explicit `request_idr()` — just take whatever comes off the
        //    queue first.
        //
        //    `pts_epoch(session_start)`: the pipeline stamps every packet
        //    with `(now - pts_epoch).as_nanos()`. The TimeSync responder
        //    below stamps t2/t3 with `session_start.elapsed()`. Both must
        //    use the same anchor — otherwise the Android HUD reads a
        //    multi-second e2e (the gap between session_start and pipeline
        //    init is the VDD enable + settle + engine bring-up time, ~2 s
        //    on a cold start).
        let engine_detail = format!(
            "{}x{}@{} {:?} {} Mbps on {} \"{}\" (adapter \"{}\", vendor 0x{:04X})",
            capture_monitor.width,
            capture_monitor.height,
            self.cfg.fps,
            self.cfg.codec,
            self.cfg.bitrate_bps / 1_000_000,
            capture_monitor.device_name,
            if capture_monitor.looks_virtual {
                "virtual"
            } else {
                "monitor"
            },
            capture_monitor.adapter_name,
            capture_monitor.adapter_vendor_id,
        );
        let engine = Engine::builder(capture_monitor)
            .codec(self.cfg.codec)
            .bitrate_bps(self.cfg.bitrate_bps)
            .fps(self.cfg.fps)
            .pts_epoch(session_start)
            .start()
            .map_err(|source| SessionError::EngineStart {
                detail: engine_detail,
                source,
            })?;

        // 5. Build the unified pen+touch injector and the input→output
        //    coordinate transform. InputInjector::new sets
        //    PER_MONITOR_AWARE_V2 process-wide so captured coords +
        //    injection coords are both physical pixels (gate-2 §4.4b).
        //    A single WinRT InputInjector instance handles both pen and
        //    touch — agile object, safe to call from any tokio worker.
        let injector = Arc::new(Mutex::new(self.make_injector()?));
        injector
            .lock()
            .await
            .set_release_bindings_on_leave(android.protocol_version >= CLIENT_PROTOCOL_REAL_LEAVE);
        // Apply user-configured pen-button bindings (issue #6). The
        // injector starts with `PenButtonProfile::default()` baked in;
        // overwriting it here makes the saved settings.json bindings
        // actually take effect on each session.
        injector
            .lock()
            .await
            .set_pen_profile(self.cfg.pen_profile.clone());
        // The tablet shows the video as captured, so pen coordinates turn
        // with the video's rotation. That is not always the output's
        // rotation: the virtual display driver delivers a rotated desktop
        // upright, and rotating the pen then put it 90 degrees off.
        let rotation_deg = engine.frame_rotation_degrees();
        let coords = AffineTransform::from_normalized_to_rect(
            engine.monitor().desktop_coords.0,
            engine.monitor().desktop_coords.1,
            engine.monitor().width,
            engine.monitor().height,
            rotation_deg,
        );

        // 5. Wait for the first keyframe so we can derive csd-0. The engine
        //    just started; first packet is the IDR. 5 s timeout absorbs DDA
        //    cold-start (Sunshine reports first AcquireNextFrame can take
        //    400-800 ms on hot reconfig).
        let queue = engine.packet_queue();
        let first_pkt = wait_for_keyframe(&queue, Duration::from_secs(5)).await?;
        // Codec-specific parameter-set extraction:
        //   H.264 csd-0 = SPS (NAL 7) + PPS (NAL 8)
        //   HEVC  csd-0 = VPS (NAL 32) + SPS (NAL 33) + PPS (NAL 34)
        let (csd0, codec_wire_id) = match self.cfg.codec {
            Codec::H264 => (extract_h264_nals(&first_pkt.bytes, &[7, 8]), CODEC_H264),
            Codec::Hevc => (
                extract_hevc_nals(&first_pkt.bytes, &[32, 33, 34]),
                CODEC_HEVC,
            ),
        };
        if csd0.is_empty() {
            // Defensive: a keyframe with no parameter sets is a violation
            // of the encoder contract. Fail loudly so the operator knows.
            return Err(SessionError::NoKeyframe(Duration::from_secs(3)));
        }

        // 6. Send HELLO_PC + VIDEO_CONFIG + the first VIDEO_FRAME.
        // The video's size, which on a rotated display is the mode's
        // unrotated size, not the desktop rectangle.
        let (video_w, video_h) = engine.frame_size();
        let hello_pc = HelloPc {
            protocol_version: 0,
            width: video_w.min(u16::MAX as u32) as u16,
            height: video_h.min(u16::MAX as u32) as u16,
            codec: codec_wire_id,
            bitrate_bps: self.cfg.bitrate_bps,
            fps: self.cfg.fps.min(255) as u8,
        };
        write_frame(&mut writer, MSG_HELLO_PC, &hello_pc.encode()).await?;

        // CLIENT_CONFIG ships right after HELLO_PC. The wire id 0x07 was
        // unused in v0 clients, so any older client gracefully skips it
        // (read_frame returns Ok and the dispatch loop's `_` arm drops
        // unknown ids). New clients toggle the HUD based on bit 0.
        let client_cfg = ClientConfig {
            flags: if self.cfg.hud_enabled {
                CLIENT_CFG_FLAG_HUD
            } else {
                0
            },
        };
        write_frame(&mut writer, MSG_CLIENT_CONFIG, &client_cfg.encode()).await?;

        write_frame(&mut writer, MSG_VIDEO_CONFIG, &csd0).await?;
        let first_vf = VideoFrame {
            pts_ns: first_pkt.pts_ns,
            flags: FRAME_FLAG_KEYFRAME,
            capture_us: None,
            encode_us: None,
            coded: first_pkt.bytes.clone(),
        };
        write_frame(&mut writer, MSG_VIDEO_FRAME, &first_vf.encode()).await?;
        writer.flush().await?;

        if let Some(tx) = &events {
            let _ = tx
                .send(SessionEvent::Connected {
                    peer: peer_label.clone(),
                    device_width: android.display_width,
                    device_height: android.display_height,
                })
                .await;
        }

        // 7. Spawn the three pumps.
        let stats = Arc::new(Stats::default());
        let writer = Arc::new(Mutex::new(writer));
        let stop = Arc::new(tokio::sync::Notify::new());

        // IDR-request relay: read_loop signals here, run() owns the engine
        // and calls request_idr() in response. Avoids needing to share &Engine
        // across tasks.
        let (idr_tx, mut idr_rx) = tokio::sync::mpsc::unbounded_channel::<()>();

        let mut frame_pump = tokio::spawn(frame_pump(
            queue.clone(),
            writer.clone(),
            stats.clone(),
            stop.clone(),
            idr_tx.clone(),
            self.cfg.motion_idr_threshold_bytes,
            self.cfg.motion_idr_min_interval,
        ));

        let telemetry_pump = tokio::spawn(telemetry_pump(
            writer.clone(),
            stats.clone(),
            queue.clone(),
            stop.clone(),
        ));

        let periodic_idr = self
            .cfg
            .idr_interval
            .filter(|period| !period.is_zero())
            .map(|period| {
                eprintln!("[session] periodic IDR enabled: every {period:?}");
                let tx = idr_tx.clone();
                tokio::spawn(async move {
                    loop {
                        tokio::time::sleep(period).await;
                        if tx.send(()).is_err() {
                            break;
                        }
                    }
                })
            });

        let vscreen = virtual_screen();
        let trace = self.open_trace(
            &android,
            (
                engine.monitor().desktop_coords.0,
                engine.monitor().desktop_coords.1,
                engine.monitor().width,
                engine.monitor().height,
                rotation_deg,
            ),
            vscreen,
        );
        let dispatch = tokio::spawn(read_loop(
            reader,
            writer.clone(),
            injector.clone(),
            coords,
            vscreen,
            trace,
            idr_tx,
            session_start,
            self.cfg.disable_touch,
        ));

        // 8. Wait for the read loop to finish, while servicing IDR requests.
        // The optional `finish` arm lets the caller request a clean
        // wrap-up (used by GUI Pause) — we abort the read task and fall
        // through to the cleanup path below so MSG_PC_GOODBYE still
        // goes out.
        let mut dispatch = dispatch;
        let mut finish_fut: Pin<Box<dyn Future<Output = ()> + Send>> = match finish {
            Some(rx) => Box::pin(async move {
                let _ = rx.await;
            }),
            None => Box::pin(std::future::pending()),
        };
        let mut pump_done = false;
        let read_result: Result<(), SessionError> = loop {
            tokio::select! {
                // The video pump only ends early if the client went away
                // (the read loop notices that too) or the engine died: then
                // end the session with the engine's reason instead of
                // keeping a frozen stream alive.
                _ = &mut frame_pump, if !pump_done => {
                    pump_done = true;
                    if let Some(why) = engine.failure() {
                        eprintln!("[session] engine stopped: {why}");
                        dispatch.abort();
                        let _ = (&mut dispatch).await;
                        break Err(SessionError::EngineStopped(why));
                    }
                }
                r = &mut dispatch => match r {
                    Ok(inner) => break inner,
                    Err(join_err) => {
                        break Err(SessionError::Io(std::io::Error::other(
                            format!("read_loop join: {join_err}")
                        )));
                    }
                },
                Some(()) = idr_rx.recv() => {
                    engine.request_idr();
                }
                _ = &mut finish_fut => {
                    eprintln!("[session] finish signal — aborting read loop, sending MSG_PC_GOODBYE");
                    dispatch.abort();
                    // Wait for the task to be gone so its injector handle is
                    // dropped before teardown continues (deterministic
                    // release of held input, before the engine / VDD stop).
                    let _ = (&mut dispatch).await;
                    break Ok(());
                }
            }
        };

        if let Some(task) = periodic_idr {
            task.abort();
        }
        // Last handle to the injector: its Drop releases any held keys /
        // buttons and lifts the pen while the target monitor still exists.
        drop(injector);
        stop.notify_waiters();
        if !pump_done
            && tokio::time::timeout(Duration::from_millis(500), &mut frame_pump)
                .await
                .is_err()
        {
            frame_pump.abort();
        }
        let mut telemetry_pump = telemetry_pump;
        if tokio::time::timeout(Duration::from_millis(500), &mut telemetry_pump)
            .await
            .is_err()
        {
            telemetry_pump.abort();
        }

        // 9. Send PC_GOODBYE so the Android side logs a clean shutdown.
        {
            let mut w = writer.lock().await;
            let _ = write_frame(&mut *w, MSG_PC_GOODBYE, &[]).await;
            let _ = w.flush().await;
        }
        let _ = engine.stop();
        // VddController's Drop runs Disable-PnpDevice via the elevated
        // helper after this scope exits. Windows clears the extend
        // topology automatically when the VDD output disappears, so
        // we don't need to call SetDisplayConfig ourselves on the way
        // out.

        if let Some(tx) = &events {
            match &read_result {
                Ok(()) => {
                    let _ = tx.send(SessionEvent::Disconnected).await;
                }
                Err(e) => {
                    let _ = tx.send(SessionEvent::Errored(format!("{e}"))).await;
                }
            }
        }
        read_result
    }

    /// Screen-off variant of `run`: handshake through `MSG_CLIENT_CONFIG`
    /// then only the input read loop — no engine, no video / telemetry
    /// pumps.
    async fn run_screen_off(
        self,
        transport: Arc<dyn Transport>,
        events: Option<tokio::sync::mpsc::Sender<SessionEvent>>,
        finish: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> Result<(), SessionError> {
        debug_assert!(
            self.cfg.vdd.is_none(),
            "screen_off + VDD configured — service.rs should have gated this"
        );

        let session_start = Instant::now();

        let stream = transport.accept().await?;
        let TransportStream {
            mut reader,
            mut writer,
            peer_label,
        } = stream;

        if let Some(tx) = &events {
            let _ = tx
                .send(SessionEvent::Connecting {
                    peer: peer_label.clone(),
                })
                .await;
        }

        let (msg_id, payload) = read_frame(&mut reader).await?;
        if msg_id != MSG_HELLO_ANDROID {
            return Err(SessionError::UnexpectedHandshakeMessage(msg_id));
        }
        let android = HelloAndroid::decode(&payload)?;
        eprintln!(
            "[session] HELLO_ANDROID (screen_off) from {}: tablet {}x{} pen_max_pressure={}",
            peer_label, android.display_width, android.display_height, android.pen_max_pressure,
        );

        // `InputInjector::new` sets PER_MONITOR_AWARE_V2 process-wide.
        // We must build it before re-enumerating monitors, otherwise
        // DXGI reports DIPs on scaled displays.
        let injector = Arc::new(Mutex::new(self.make_injector()?));
        {
            let mut inj = injector.lock().await;
            inj.set_pen_profile(self.cfg.pen_profile.clone());
            inj.set_release_bindings_on_leave(
                android.protocol_version >= CLIENT_PROTOCOL_REAL_LEAVE,
            );
        }

        // Re-enumerate now that DPI awareness is set. Match by LUID +
        // device_name; fall back to cached info on error.
        let monitor = match Engine::list_monitors() {
            Ok(mons) => mons
                .into_iter()
                .find(|m| {
                    m.adapter_luid == self.cfg.monitor.adapter_luid
                        && m.device_name == self.cfg.monitor.device_name
                })
                .unwrap_or_else(|| self.cfg.monitor.clone()),
            Err(e) => {
                eprintln!(
                    "[session] screen_off — re-enumerate monitors failed: {e:?}; using cached info"
                );
                self.cfg.monitor.clone()
            }
        };
        eprintln!(
            "[session] screen_off — capture+encode SKIPPED; pen targets {} ({}x{} at {:?})",
            monitor.device_name, monitor.width, monitor.height, monitor.desktop_coords,
        );

        let rotation_deg: u32 = match monitor.rotation {
            2 => 90,
            3 => 180,
            4 => 270,
            _ => 0,
        };
        let coords = AffineTransform::from_normalized_to_rect(
            monitor.desktop_coords.0,
            monitor.desktop_coords.1,
            monitor.width,
            monitor.height,
            rotation_deg,
        );

        let codec_wire_id = match self.cfg.codec {
            Codec::H264 => CODEC_H264,
            Codec::Hevc => CODEC_HEVC,
        };
        let hello_pc = HelloPc {
            protocol_version: 0,
            width: monitor.width.min(u16::MAX as u32) as u16,
            height: monitor.height.min(u16::MAX as u32) as u16,
            codec: codec_wire_id,
            bitrate_bps: self.cfg.bitrate_bps,
            fps: self.cfg.fps.min(255) as u8,
        };
        write_frame(&mut writer, MSG_HELLO_PC, &hello_pc.encode()).await?;

        let mut cfg_flags = CLIENT_CFG_FLAG_SCREEN_OFF;
        if self.cfg.hud_enabled {
            cfg_flags |= CLIENT_CFG_FLAG_HUD;
        }
        let client_cfg = ClientConfig { flags: cfg_flags };
        write_frame(&mut writer, MSG_CLIENT_CONFIG, &client_cfg.encode()).await?;
        writer.flush().await?;

        if let Some(tx) = &events {
            let _ = tx
                .send(SessionEvent::Connected {
                    peer: peer_label.clone(),
                    device_width: android.display_width,
                    device_height: android.display_height,
                })
                .await;
        }

        let writer = Arc::new(Mutex::new(writer));
        // read_loop wants an idr sender; with no engine we just drop the rx.
        let (idr_tx, _idr_rx) = tokio::sync::mpsc::unbounded_channel::<()>();

        // `select!` between the read loop and `finish`: whichever
        // completes first wins, the other is dropped. Both paths fall
        // through to the MSG_PC_GOODBYE write below. Routing `finish`
        // through here (instead of letting the caller drop the whole
        // future on Pause) is what keeps that write reachable.
        let vscreen = virtual_screen();
        let trace = self.open_trace(
            &android,
            (
                monitor.desktop_coords.0,
                monitor.desktop_coords.1,
                monitor.width,
                monitor.height,
                rotation_deg,
            ),
            vscreen,
        );
        let read_future = read_loop(
            reader,
            writer.clone(),
            injector,
            coords,
            vscreen,
            trace,
            idr_tx,
            session_start,
            self.cfg.disable_touch,
        );
        let finish_fut: Pin<Box<dyn Future<Output = ()> + Send>> = match finish {
            Some(rx) => Box::pin(async move {
                let _ = rx.await;
            }),
            None => Box::pin(std::future::pending()),
        };
        let read_result = tokio::select! {
            r = read_future => r,
            _ = finish_fut => {
                eprintln!("[session] finish signal (screen_off) — sending MSG_PC_GOODBYE");
                Ok(())
            }
        };

        {
            let mut w = writer.lock().await;
            let _ = write_frame(&mut *w, MSG_PC_GOODBYE, &[]).await;
            let _ = w.flush().await;
        }

        if let Some(tx) = &events {
            match &read_result {
                Ok(()) => {
                    let _ = tx.send(SessionEvent::Disconnected).await;
                }
                Err(e) => {
                    let _ = tx.send(SessionEvent::Errored(format!("{e}"))).await;
                }
            }
        }
        read_result
    }
}

async fn wait_for_keyframe(
    queue: &Arc<penflow_core::packet_queue::PacketQueue<EncodedPacket>>,
    timeout: Duration,
) -> Result<EncodedPacket, SessionError> {
    let trace = std::env::var_os("PENFLOW_PIPELINE_TRACE").is_some();
    let start = Instant::now();
    let deadline = start + timeout;
    let mut popped_total: u32 = 0;
    while Instant::now() < deadline {
        let q = queue.clone();
        let pkt = tokio::task::spawn_blocking(move || q.pop_timeout(Duration::from_millis(100)))
            .await
            .map_err(|e| std::io::Error::other(format!("blocking pop join: {e}")))?;
        if let Some(p) = pkt {
            popped_total += 1;
            if p.is_keyframe {
                if trace {
                    eprintln!(
                        "[wait_for_keyframe] got keyframe after {:.2}s, total={}",
                        start.elapsed().as_secs_f64(),
                        popped_total
                    );
                }
                return Ok(p);
            }
            // Drop non-keyframes that arrived before the IDR.
        }
    }
    eprintln!(
        "[wait_for_keyframe] TIMEOUT after {:?}: popped {} non-keyframe packets, queue depth on exit: {}",
        timeout, popped_total, queue.stats().depth
    );
    Err(SessionError::NoKeyframe(timeout))
}

async fn frame_pump(
    queue: Arc<penflow_core::packet_queue::PacketQueue<EncodedPacket>>,
    writer: Arc<Mutex<Box<dyn AsyncWrite + Send + Unpin>>>,
    stats: Arc<Stats>,
    stop: Arc<tokio::sync::Notify>,
    idr_tx: tokio::sync::mpsc::UnboundedSender<()>,
    motion_idr_threshold_bytes: Option<usize>,
    motion_idr_min_interval: Duration,
) {
    let mut last_motion_idr = Instant::now() - motion_idr_min_interval;
    // Set when overflow dropped frames: everything up to the next keyframe
    // references a frame the tablet never got, so it would smear the
    // picture until the encoder's next natural IDR. Skip it instead (the
    // tablet holds the last good frame) and ask for an IDR right away.
    let mut resync_since: Option<Instant> = None;
    let mut last_resync_idr = Instant::now();
    loop {
        let q = queue.clone();
        let pop =
            tokio::task::spawn_blocking(move || q.pop_timeout_marked(Duration::from_millis(200)));
        tokio::select! {
            _ = stop.notified() => return,
            r = pop => {
                let (pkt, gap) = match r {
                    Ok(Some(p)) => p,
                    // Closed = the producer is gone for good (engine
                    // stopped or failed); an open, empty queue just means
                    // no new frame within the timeout.
                    Ok(None) if queue.stats().closed => return,
                    Ok(None) => continue,
                    Err(_) => return,
                };
                if pkt.is_keyframe {
                    if let Some(since) = resync_since.take() {
                        eprintln!(
                            "[frame_pump] resynced on a keyframe after {:?}",
                            since.elapsed()
                        );
                    }
                } else {
                    if gap && resync_since.is_none() {
                        eprintln!(
                            "[frame_pump] frames dropped (consumer too slow); skipping to the next keyframe"
                        );
                        resync_since = Some(Instant::now());
                        last_resync_idr = Instant::now() - RESYNC_IDR_RETRY;
                    }
                    if resync_since.is_some() {
                        // The engine coalesces requests; re-ask now and then
                        // in case one was swallowed by a pending IDR.
                        if last_resync_idr.elapsed() >= RESYNC_IDR_RETRY {
                            let _ = idr_tx.send(());
                            last_resync_idr = Instant::now();
                        }
                        stats.frames_skipped.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                }
                let is_keyframe = pkt.is_keyframe;
                let coded_len = pkt.bytes.len();
                let encode_us = pkt.encode_us;
                let mut flags = if is_keyframe { FRAME_FLAG_KEYFRAME } else { 0 };
                if encode_us.is_some() {
                    flags |= FRAME_FLAG_EXTENDED;
                }
                let vf = VideoFrame {
                    pts_ns: pkt.pts_ns,
                    flags,
                    capture_us: None,
                    encode_us,
                    coded: pkt.bytes,
                };
                let bytes = encode_frame(MSG_VIDEO_FRAME, &vf.encode());
                let mut w = writer.lock().await;
                if let Err(e) = w.write_all(&bytes).await {
                    eprintln!("[frame_pump] write failed: {e}");
                    return;
                }
                if let Err(e) = w.flush().await {
                    eprintln!("[frame_pump] flush failed: {e}");
                    return;
                }
                if let Some(threshold) = motion_idr_threshold_bytes {
                    if !is_keyframe
                        && coded_len >= threshold
                        && last_motion_idr.elapsed() >= motion_idr_min_interval
                    {
                        eprintln!(
                            "[frame_pump] large P-frame ({} B >= {} B); requesting recovery IDR",
                            coded_len, threshold
                        );
                        let _ = idr_tx.send(());
                        last_motion_idr = Instant::now();
                    }
                }
                stats.frames.fetch_add(1, Ordering::Relaxed);
                if let Some(us) = encode_us {
                    stats.record_encode_us(us);
                }
                let depth = queue.stats().depth as u32;
                stats.queue_depth.store(depth, Ordering::Relaxed);
            }
        }
    }
}

async fn telemetry_pump(
    writer: Arc<Mutex<Box<dyn AsyncWrite + Send + Unpin>>>,
    stats: Arc<Stats>,
    queue: Arc<penflow_core::packet_queue::PacketQueue<EncodedPacket>>,
    stop: Arc<tokio::sync::Notify>,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.tick().await; // skip the immediate first tick
    loop {
        tokio::select! {
            _ = stop.notified() => return,
            _ = interval.tick() => {
                let frames = stats.frames.swap(0, Ordering::Relaxed);
                let queue_stats = queue.stats();
                // Cumulative: dropped by the queue plus skipped while
                // waiting for a keyframe; both never reach the tablet.
                let dropped = (queue_stats.dropped_overflow as u32)
                    .saturating_add(stats.frames_skipped.load(Ordering::Relaxed));
                let depth = queue_stats.depth.min(u8::MAX as usize) as u8;
                let (encode_us_avg, encode_us_p99) = stats.encode_us_summary();
                let t = Telemetry {
                    frames,
                    dropped,
                    capture_us_avg: 0,
                    encode_us_avg,
                    encode_us_p99,
                    queue_depth: depth,
                };
                let bytes = encode_frame(MSG_TELEMETRY, &t.encode());
                let mut w = writer.lock().await;
                if w.write_all(&bytes).await.is_err() { return; }
                if w.flush().await.is_err() { return; }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
/// Virtual-screen rect `(x, y, w, h)`. Captured once per session —
/// topology changes need a session restart for the rest of the engine
/// anyway.
fn virtual_screen() -> (i32, i32, u32, u32) {
    #[cfg(windows)]
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as u32,
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as u32,
        )
    }
    #[cfg(not(windows))]
    (0, 0, 1, 1)
}

/// Pass on a held `leave` before the read loop ends.
async fn flush_leave(
    filter: &mut LeaveFilter,
    injector: &Mutex<InputInjector>,
    coords: &AffineTransform,
    vscreen: (i32, i32, u32, u32),
) {
    if let Some(leave) = filter.flush() {
        inject_pen_event(injector, &leave, coords, vscreen).await;
    }
}

async fn inject_pen_event(
    injector: &Mutex<InputInjector>,
    ev: &PenEvent,
    coords: &AffineTransform,
    vscreen: (i32, i32, u32, u32),
) {
    let sample = pen_sample_from_event(ev, coords, vscreen);
    if let Err(e) = injector.lock().await.inject_pen(&sample) {
        eprintln!("[read_loop] pen inject failed: {e:?}");
    }
}

/// Wire pen event → injector sample. Pure, so trace replay maps events
/// exactly like a live session.
///
/// `x`/`y` are desktop pixels for the synthetic-pointer path; the VMulti
/// logical coords are scaled across the virtual screen.
pub fn pen_sample_from_event(
    pe: &PenEvent,
    coords: &AffineTransform,
    vscreen: (i32, i32, u32, u32),
) -> PenSample {
    let (x, y) = coords.map_to_pixel(pe.x_norm, pe.y_norm);
    let (x_logical, y_logical) = coords.map_to_vmulti(pe.x_norm, pe.y_norm, vscreen);
    PenSample {
        x,
        y,
        x_logical,
        y_logical,
        pressure: pe.pressure,
        tilt_x_deg: pe.tilt_x as i32,
        tilt_y_deg: pe.tilt_y as i32,
        in_range: pe.phase != 4,               // 4 = leave
        in_contact: matches!(pe.phase, 1 | 2), // down or move
        eraser: pe.tool == 1,
        buttons: pe.buttons,
        captured_at: None,
    }
}

/// Wire touch event → injector snapshot (only contacts currently down;
/// the injector derives Down/Up from the diff with the previous snapshot).
pub fn touch_points_from_event(te: &TouchEvent, coords: &AffineTransform) -> Vec<TouchPoint> {
    te.contacts
        .iter()
        .map(|c| {
            let (x, y) = coords.map_to_pixel(c.x_norm, c.y_norm);
            TouchPoint {
                id: c.pointer_id as u32,
                x,
                y,
                state: TouchState::Update,
            }
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn read_loop<R: AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    writer: Arc<Mutex<Box<dyn AsyncWrite + Send + Unpin>>>,
    injector: Arc<Mutex<InputInjector>>,
    coords: AffineTransform,
    vscreen: (i32, i32, u32, u32),
    mut trace: Option<TraceWriter>,
    idr_tx: tokio::sync::mpsc::UnboundedSender<()>,
    session_start: Instant,
    disable_touch: bool,
) -> Result<(), SessionError> {
    // Frames are read on their own task: `read_frame` is not cancel-safe, so
    // it can't sit in a `select!` next to the leave-filter timer.
    let (frame_tx, mut frame_rx) = tokio::sync::mpsc::channel(256);
    let reader_task = tokio::spawn(async move {
        loop {
            let r = read_frame(&mut reader).await;
            let end = r.is_err();
            if frame_tx.send(r).await.is_err() || end {
                break;
            }
        }
    });
    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _reader_guard = AbortOnDrop(reader_task);

    let mut leave_filter = LeaveFilter::new();
    // Test-only switch: reproduce the pre-filter behaviour (A/B runs).
    let filter_leaves = std::env::var("PENFLOW_DISABLE_LEAVE_FILTER").as_deref() != Ok("1");
    loop {
        let deadline = leave_filter.deadline();
        let next = tokio::select! {
            r = frame_rx.recv() => r,
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now).into()),
                if deadline.is_some() =>
            {
                if let Some(leave) = leave_filter.flush() {
                    inject_pen_event(&injector, &leave, &coords, vscreen).await;
                }
                continue;
            }
        };
        let (msg_id, payload) = match next {
            Some(Ok(v)) => v,
            Some(Err(penflow_protocol::ProtocolError::Io(e)))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
                ) =>
            {
                flush_leave(&mut leave_filter, &injector, &coords, vscreen).await;
                return Ok(());
            }
            Some(Err(e)) => return Err(e.into()),
            None => {
                flush_leave(&mut leave_filter, &injector, &coords, vscreen).await;
                return Ok(());
            }
        };

        if let Some(t) = trace.as_mut() {
            if let Err(e) = t.record(msg_id, &payload) {
                eprintln!("[read_loop] input trace write failed, stopping trace: {e}");
                trace = None;
            }
        }

        match msg_id {
            MSG_PEN_EVENT => {
                let pe = PenEvent::decode(&payload)?;
                if filter_leaves {
                    for ev in leave_filter.push(pe, Instant::now()) {
                        inject_pen_event(&injector, &ev, &coords, vscreen).await;
                    }
                } else {
                    inject_pen_event(&injector, &pe, &coords, vscreen).await;
                }
            }
            MSG_TOUCH_EVENT => {
                let te = TouchEvent::decode(&payload)?;
                if disable_touch {
                    // Release any fingers that were touching the tablet
                    // when the toggle flipped on; otherwise the OS would
                    // see them as stuck-pressed until the next session.
                    let mut inj = injector.lock().await;
                    if let Err(e) = inj.inject_touch(&[]) {
                        eprintln!("[read_loop] touch lift (disable_touch) failed: {e:?}");
                    }
                    continue;
                }
                let snapshot = touch_points_from_event(&te, &coords);
                let mut inj = injector.lock().await;
                if let Err(e) = inj.inject_touch(&snapshot) {
                    eprintln!("[read_loop] touch inject failed: {e:?}");
                }
            }
            MSG_TIME_SYNC_REQ => {
                let req = TimeSyncReq::decode(&payload)?;
                let pc_t2_ns = session_start.elapsed().as_nanos() as i64;
                // Measure t3 immediately before write so it's tighter.
                let pc_t3_ns = session_start.elapsed().as_nanos() as i64;
                let resp = TimeSyncResp {
                    android_t1_ns: req.android_t1_ns,
                    pc_t2_ns,
                    pc_t3_ns,
                };
                let mut w = writer.lock().await;
                if write_frame(&mut *w, MSG_TIME_SYNC_RESP, &resp.encode())
                    .await
                    .is_err()
                {
                    return Ok(());
                }
                let _ = w.flush().await;
            }
            MSG_REQUEST_IDR => {
                // Forward to run() which holds the engine.
                let _ = idr_tx.send(());
            }
            MSG_ANDROID_GOODBYE => {
                eprintln!("[read_loop] android sent goodbye");
                flush_leave(&mut leave_filter, &injector, &coords, vscreen).await;
                return Ok(());
            }
            other => {
                eprintln!(
                    "[read_loop] unhandled msg 0x{other:02x} len={}",
                    payload.len()
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A closed packet queue (engine stopped or died) must end the video
    /// pump promptly; it used to spin on empty pops forever, so a dead
    /// capture thread looked like a frozen but "connected" session.
    #[tokio::test]
    async fn frame_pump_exits_when_queue_closes() {
        let queue = penflow_core::packet_queue::PacketQueue::<EncodedPacket>::new(4);
        let writer: Arc<Mutex<Box<dyn AsyncWrite + Send + Unpin>>> =
            Arc::new(Mutex::new(Box::new(tokio::io::sink())));
        let (idr_tx, _idr_rx) = tokio::sync::mpsc::unbounded_channel();
        let pump = tokio::spawn(frame_pump(
            queue.clone(),
            writer,
            Arc::new(Stats::default()),
            Arc::new(tokio::sync::Notify::new()),
            idr_tx,
            None,
            Duration::from_millis(250),
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;
        queue.close();
        tokio::time::timeout(Duration::from_secs(2), pump)
            .await
            .expect("frame_pump kept running after the queue closed")
            .unwrap();
    }

    fn packet(pts: i64, key: bool) -> EncodedPacket {
        EncodedPacket {
            bytes: vec![pts as u8; 4],
            pts_ns: pts,
            is_keyframe: key,
            encode_us: None,
        }
    }

    /// Frames the PTS values the pump wrote, in order.
    fn written_pts(buf: &[u8]) -> Vec<i64> {
        let mut out = Vec::new();
        let mut rest = buf;
        while rest.len() >= 5 {
            let len = u32::from_be_bytes(rest[1..5].try_into().unwrap()) as usize;
            let payload = &rest[5..5 + len];
            out.push(i64::from_be_bytes(payload[..8].try_into().unwrap()));
            rest = &rest[5 + len..];
        }
        out
    }

    /// When the queue overflows, the oldest frames are dropped. The frames
    /// after the gap reference frames the tablet never got, so sending them
    /// smears the picture until the next keyframe (up to the GOP length).
    /// The pump must skip them, ask for an IDR, and resume at the keyframe.
    #[tokio::test]
    async fn frame_pump_resyncs_on_a_keyframe_after_dropped_frames() {
        let queue = penflow_core::packet_queue::PacketQueue::<EncodedPacket>::new(2);
        // Capacity 2: pushing 1..=4 drops 1 (the keyframe) and 2.
        queue.push(packet(1, true));
        queue.push(packet(2, false));
        queue.push(packet(3, false));
        queue.push(packet(4, false));
        let (client, mut server) = tokio::io::duplex(1 << 16);
        let writer: Arc<Mutex<Box<dyn AsyncWrite + Send + Unpin>>> =
            Arc::new(Mutex::new(Box::new(client)));
        let (idr_tx, mut idr_rx) = tokio::sync::mpsc::unbounded_channel();
        let pump = tokio::spawn(frame_pump(
            queue.clone(),
            writer,
            Arc::new(Stats::default()),
            Arc::new(tokio::sync::Notify::new()),
            idr_tx,
            None,
            Duration::from_millis(250),
        ));
        tokio::time::timeout(Duration::from_secs(2), idr_rx.recv())
            .await
            .expect("no IDR requested after frames were dropped")
            .unwrap();
        queue.push(packet(5, true));
        queue.push(packet(6, false));
        tokio::time::sleep(Duration::from_millis(100)).await;
        queue.close();
        tokio::time::timeout(Duration::from_secs(2), pump)
            .await
            .unwrap()
            .unwrap();
        let mut buf = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut server, &mut buf)
            .await
            .unwrap();
        assert_eq!(written_pts(&buf), vec![5, 6]);
    }
}
