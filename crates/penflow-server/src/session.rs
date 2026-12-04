//! One Penflow session: handshake, video, input.
//!
//! 1. `transport.accept()`, then [`Outbound`] takes the write half: from
//!    here on every message to the tablet goes through that one task,
//!    control before video, each write with a deadline.
//! 2. `MSG_HELLO_ANDROID` (with a timeout).
//! 3. Bring up the virtual display if there is one, then start the engine
//!    (both on blocking threads, both cancellable by `finish`).
//! 4. Wait for the first keyframe, send `HELLO_PC`, `CLIENT_CONFIG`,
//!    `VIDEO_CONFIG` and that frame.
//! 5. Run the frame pump, the telemetry pump and the read loop (input,
//!    time sync, keyframe requests; it ends a connection that goes silent)
//!    until the tablet leaves, a write fails, the engine dies, or the
//!    caller asks to finish.
//! 6. Every way out sends `PC_GOODBYE`, then stops the engine and releases
//!    the virtual display.

use std::collections::VecDeque;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use thiserror::Error;
use tokio::io::AsyncRead;
use tokio::sync::Mutex;

use penflow_core::encoder::{Codec, EncodedPacket};
use penflow_core::inject::coords::AffineTransform;
use penflow_core::inject::model::PenBackendKind;
use penflow_core::inject::win_ink::InputInjector;
use penflow_core::inject::{PenSample, TouchPoint, TouchState};
use penflow_core::monitors::MonitorInfo;
use penflow_core::Engine;
use penflow_protocol::{
    extract_h264_nals, extract_hevc_nals, read_frame, ClientConfig, HelloAndroid, HelloPc,
    PenEvent, Telemetry, TimeSyncReq, TouchEvent, VideoFrame, CLIENT_CFG_FLAG_HUD,
    CLIENT_CFG_FLAG_SCREEN_OFF, CLIENT_PROTOCOL_REAL_LEAVE, CLIENT_PROTOCOL_STREAM_RESTART,
    CODEC_CAPS_H264, CODEC_CAPS_HEVC, CODEC_H264, CODEC_HEVC, FRAME_FLAG_EXTENDED,
    FRAME_FLAG_KEYFRAME, MSG_ANDROID_GOODBYE, MSG_CLIENT_CONFIG, MSG_HELLO_ANDROID, MSG_HELLO_PC,
    MSG_PEN_EVENT, MSG_REQUEST_IDR, MSG_TELEMETRY, MSG_TIME_SYNC_REQ, MSG_TOUCH_EVENT,
    MSG_VIDEO_CONFIG, MSG_VIDEO_FRAME,
};
use penflow_transport::{Transport, TransportStream};

#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::leave_filter::LeaveFilter;
use crate::outbound::Outbound;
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

    /// The transport could not accept a connection; the caller should
    /// open it again.
    #[error("accepting a connection: {0}")]
    Accept(#[source] std::io::Error),

    /// The tablet connected but sent no `MSG_HELLO_ANDROID` in time.
    #[error("no HELLO from the tablet within {0:?}")]
    HelloTimeout(Duration),

    /// Nothing arrived from the tablet for this long (it pings every
    /// second): the connection is dead.
    #[error("nothing from the tablet for {0:?}")]
    ReadIdle(Duration),

    /// A write to the tablet did not finish in time: it stopped reading.
    #[error("the tablet stopped reading (a write took over {0:?})")]
    WriteTimeout(Duration),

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
        /// Where pen input goes: VMulti, or the synthetic pen without it.
        pen_backend: PenBackendKind,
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

/// How long the tablet has to send `HELLO_ANDROID` after connecting.
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);

/// A session that hears nothing from the tablet this long is dead. The
/// tablet sends a time-sync request every second.
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(10);

/// Engine restarts allowed within [`RESTART_WINDOW`]; one more ends the
/// session.
const MAX_RESTARTS: usize = 3;
const RESTART_WINDOW: Duration = Duration::from_secs(60);

/// Recent engine restarts, to stop a restart loop.
#[derive(Default)]
struct Restarts(VecDeque<Instant>);

impl Restarts {
    /// Record a restart if the budget allows one.
    fn allow(&mut self) -> bool {
        let now = Instant::now();
        while self
            .0
            .front()
            .is_some_and(|t| now.duration_since(*t) > RESTART_WINDOW)
        {
            self.0.pop_front();
        }
        if self.0.len() >= MAX_RESTARTS {
            return false;
        }
        self.0.push_back(now);
        true
    }
}

/// How long the end of a session waits for the goodbye to be written.
const GOODBYE_TIMEOUT: Duration = Duration::from_secs(3);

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
            client_protocol: Some(android.protocol_version),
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

    /// Run one session: accept a connection, do the handshake, stream video
    /// and dispatch input until the client disconnects.
    ///
    /// `events` (optional) receives lifecycle notifications.
    ///
    /// `finish` (optional): when the caller sends on (or drops) the matching
    /// `Sender`, the session wraps up at whatever stage it is in (waiting
    /// for a connection, starting the virtual display or the engine, or
    /// streaming) and says goodbye to the tablet. `None` runs until the
    /// tablet disconnects.
    pub async fn run(
        self,
        transport: Arc<dyn Transport>,
        events: Option<tokio::sync::mpsc::Sender<SessionEvent>>,
        finish: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> Result<(), SessionError> {
        let session_start = Instant::now();
        let mut finish = Finish::new(finish);

        // Accept FIRST: the engine starts after the handshake, so the
        // encoder's first keyframe isn't evicted while we wait for Android.
        let stream = match finish.unless(transport.accept()).await {
            None => return Ok(()),
            Some(r) => r.map_err(SessionError::Accept)?,
        };
        let TransportStream {
            reader,
            writer,
            peer_label,
        } = stream;
        notify(
            &events,
            SessionEvent::Connecting {
                peer: peer_label.clone(),
            },
        )
        .await;

        let (out, writer_task) = Outbound::spawn(writer, session_start);
        let link = Link {
            out,
            peer: peer_label,
            events,
            session_start,
        };
        let result = self.serve(&link, reader, &mut finish).await;

        // Every way out says goodbye: over `adb reverse` the tablet doesn't
        // see the PC close the socket, and would sit on a dead connection.
        let Link { out, events, .. } = link;
        out.goodbye();
        drop(out);
        let mut writer_task = writer_task;
        if tokio::time::timeout(GOODBYE_TIMEOUT, &mut writer_task)
            .await
            .is_err()
        {
            writer_task.abort();
        }

        notify(
            &events,
            match &result {
                Ok(()) => SessionEvent::Disconnected,
                Err(e) => SessionEvent::Errored(format!("{e}")),
            },
        )
        .await;
        result
    }

    /// Everything after the connection is accepted: HELLO, then video and
    /// input, or input only.
    async fn serve(
        self,
        link: &Link,
        mut reader: Box<dyn AsyncRead + Send + Unpin>,
        finish: &mut Finish,
    ) -> Result<(), SessionError> {
        let hello = tokio::time::timeout(HELLO_TIMEOUT, read_frame(&mut reader));
        let (msg_id, payload) = match finish.unless(hello).await {
            None => return Ok(()),
            Some(Err(_)) => return Err(SessionError::HelloTimeout(HELLO_TIMEOUT)),
            Some(Ok(Err(penflow_protocol::ProtocolError::Io(e))))
                if e.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                eprintln!("[session] {} closed before HELLO_ANDROID", link.peer);
                return Ok(());
            }
            Some(Ok(r)) => r?,
        };
        if msg_id != MSG_HELLO_ANDROID {
            return Err(SessionError::UnexpectedHandshakeMessage(msg_id));
        }
        let android = HelloAndroid::decode(&payload)?;
        eprintln!(
            "[session] HELLO_ANDROID from {}: {}x{} pen_max_pressure={} caps=0b{:08b} protocol={}{}",
            link.peer,
            android.display_width,
            android.display_height,
            android.pen_max_pressure,
            android.codec_caps,
            android.protocol_version,
            if self.cfg.screen_off { " (screen off)" } else { "" },
        );

        if self.cfg.screen_off {
            self.serve_input_only(link, reader, finish, android).await
        } else {
            self.serve_video(link, reader, finish, android).await
        }
    }

    /// Video and input. The virtual display (if any) lives exactly as long
    /// as this, and is released on a blocking thread after the engine.
    async fn serve_video(
        mut self,
        link: &Link,
        reader: Box<dyn AsyncRead + Send + Unpin>,
        finish: &mut Finish,
        android: HelloAndroid,
    ) -> Result<(), SessionError> {
        let mut vdd = self.cfg.vdd.take();
        let result = self
            .stream_video(link, reader, finish, android, &mut vdd)
            .await;
        if let Some(v) = vdd {
            let _ = tokio::task::spawn_blocking(move || drop(v)).await;
        }
        result
    }

    /// Bring up the virtual display: enable it after HELLO_ANDROID (so it
    /// only exists while a tablet is connected) and before the engine
    /// enumerates displays.
    async fn bring_up_vdd(
        &self,
        vdd: &mut Option<VddController>,
    ) -> Result<MonitorInfo, SessionError> {
        let mut v = vdd.take().expect("bring_up_vdd without a VDD");
        eprintln!(
            "[session] enabling VDD device '{}' ({})",
            v.friendly_name(),
            v.instance_id()
        );
        let instance_id = v.instance_id().to_string();
        let (v, enabled) = tokio::task::spawn_blocking(move || {
            let enabled = snapshot_attached_monitor_keys().and_then(|baseline| {
                v.enable()?;
                Ok(baseline)
            });
            (v, enabled)
        })
        .await
        .map_err(|e| std::io::Error::other(format!("VDD enable: {e}")))?;
        *vdd = Some(v);
        let baseline_attached = enabled?;

        // Windows and the driver can take a couple of seconds to publish
        // the new monitor through DXGI on a cold start.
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

        // Windows replays the last saved extend topology, which can pin a
        // stale resolution: force the configured mode when they differ.
        if let Some((target_w, target_h)) = self.cfg.vdd_target_resolution {
            if virt.width != target_w || virt.height != target_h {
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

        // DXGI can take a moment to settle a freshly attached output.
        tokio::time::sleep(Duration::from_millis(500)).await;
        Ok(virt)
    }

    async fn stream_video(
        &self,
        link: &Link,
        reader: Box<dyn AsyncRead + Send + Unpin>,
        finish: &mut Finish,
        android: HelloAndroid,
        vdd: &mut Option<VddController>,
    ) -> Result<(), SessionError> {
        let capture_monitor = if vdd.is_some() {
            match finish.unless(self.bring_up_vdd(vdd)).await {
                None => return Ok(()),
                Some(m) => m?,
            }
        } else {
            self.cfg.monitor.clone()
        };
        let mut engine = None;
        let result = self
            .stream(
                link,
                reader,
                finish,
                &android,
                &capture_monitor,
                &mut engine,
            )
            .await;
        // Tell the tablet first: stopping the engine can take a moment.
        link.out.goodbye();
        if let Some(engine) = engine {
            let _ = tokio::task::spawn_blocking(move || engine.stop()).await;
        }
        result
    }

    /// Start the engine on a blocking thread (trying routes can take
    /// seconds). Packets are stamped against `session_start`, the clock the
    /// time-sync replies use. `None`: the caller asked to finish; the
    /// blocking start then completes on its own and drops the engine.
    async fn start_engine(
        &self,
        link: &Link,
        finish: &mut Finish,
        monitor: &MonitorInfo,
        android: &HelloAndroid,
    ) -> Option<Result<Engine, SessionError>> {
        let codecs = codec_order(self.cfg.codec, android.codec_caps);
        let detail = format!(
            "{}x{}@{} {:?} {} Mbps on {} \"{}\" (adapter \"{}\", vendor 0x{:04X})",
            monitor.width,
            monitor.height,
            self.cfg.fps,
            codecs,
            self.cfg.bitrate_bps / 1_000_000,
            monitor.device_name,
            if monitor.looks_virtual {
                "virtual"
            } else {
                "monitor"
            },
            monitor.adapter_name,
            monitor.adapter_vendor_id,
        );
        let builder = Engine::builder(monitor.clone())
            .codecs(codecs)
            .bitrate_bps(self.cfg.bitrate_bps)
            .fps(self.cfg.fps)
            .pts_epoch(link.session_start);
        let joined = finish
            .unless(tokio::task::spawn_blocking(move || builder.start()))
            .await?;
        Some(match joined {
            Err(e) => Err(std::io::Error::other(format!("engine start: {e}")).into()),
            Ok(started) => started.map_err(|source| SessionError::EngineStart { detail, source }),
        })
    }

    /// Stream until the tablet leaves, a write fails, the caller asks to
    /// finish, or the engine fails and can't be restarted. `engine` holds
    /// the running engine for the caller to stop.
    ///
    /// When the engine fails (display changed, capture lost, encoder or
    /// worker died) and the client takes a new stream mid-session, the
    /// engine is started again and the tablet gets a new `HELLO_PC` and
    /// `VIDEO_CONFIG`; the connection, the input and the virtual display
    /// carry on. Older clients ignore a second `VIDEO_CONFIG`; their session
    /// ends and they reconnect.
    async fn stream(
        &self,
        link: &Link,
        reader: Box<dyn AsyncRead + Send + Unpin>,
        finish: &mut Finish,
        android: &HelloAndroid,
        monitor: &MonitorInfo,
        engine: &mut Option<Engine>,
    ) -> Result<(), SessionError> {
        let out = &link.out;
        match self.start_engine(link, finish, monitor, android).await {
            None => return Ok(()),
            Some(e) => *engine = Some(e?),
        }
        // The injector sets PER_MONITOR_AWARE_V2 process-wide, so captured
        // and injected coordinates are both physical pixels.
        let injector = Arc::new(Mutex::new(self.make_injector()?));
        {
            let mut inj = injector.lock().await;
            inj.set_release_bindings_on_leave(
                android.protocol_version >= CLIENT_PROTOCOL_REAL_LEAVE,
            );
            inj.set_pen_profile(self.cfg.pen_profile.clone());
        }
        let can_restart = android.protocol_version >= CLIENT_PROTOCOL_STREAM_RESTART;
        let mut restarts = Restarts::default();
        let stats = Arc::new(Stats::default());
        let (idr_tx, mut idr_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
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
        // Started with the first stream; runs across restarts.
        let mut reader = Some(reader);
        let mut dispatch: Option<tokio::task::JoinHandle<Result<(), SessionError>>> = None;
        let mut mapping_tx: Option<Arc<tokio::sync::watch::Sender<Mapping>>> = None;
        let mut arrangement: Option<tokio::task::JoinHandle<()>> = None;

        let result = loop {
            let running = engine.as_ref().expect("an engine is running");
            let queue = running.packet_queue();
            // The first packet is the keyframe that carries the parameter
            // sets.
            let first_pkt = match finish
                .unless(wait_for_keyframe(&queue, Duration::from_secs(5)))
                .await
            {
                None => break Ok(()),
                Some(Err(e)) => break Err(e),
                Some(Ok(p)) => p,
            };
            // H.264 csd-0 = SPS + PPS; HEVC csd-0 = VPS + SPS + PPS.
            let (csd0, codec_wire_id) = match running.codec() {
                Codec::H264 => (extract_h264_nals(&first_pkt.bytes, &[7, 8]), CODEC_H264),
                Codec::Hevc => (
                    extract_hevc_nals(&first_pkt.bytes, &[32, 33, 34]),
                    CODEC_HEVC,
                ),
            };
            if csd0.is_empty() {
                // A keyframe without parameter sets breaks the encoder
                // contract; fail loudly.
                break Err(SessionError::NoKeyframe(Duration::from_secs(5)));
            }

            // HELLO_PC (CLIENT_CONFIG on the first stream only),
            // VIDEO_CONFIG and the first frame. The video's size is the
            // mode's unrotated size on a rotated display.
            let (video_w, video_h) = running.frame_size();
            let hello_pc = HelloPc {
                protocol_version: 0,
                width: video_w.min(u16::MAX as u32) as u16,
                height: video_h.min(u16::MAX as u32) as u16,
                codec: codec_wire_id,
                bitrate_bps: self.cfg.bitrate_bps,
                fps: self.cfg.fps.min(255) as u8,
            };
            out.send(MSG_HELLO_PC, hello_pc.encode());
            if dispatch.is_none() {
                // Clients older than CLIENT_CONFIG skip the unknown id.
                let flags = if self.cfg.hud_enabled {
                    CLIENT_CFG_FLAG_HUD
                } else {
                    0
                };
                out.send(MSG_CLIENT_CONFIG, ClientConfig { flags }.encode());
            }
            out.send(MSG_VIDEO_CONFIG, csd0);
            let first_vf = VideoFrame {
                pts_ns: first_pkt.pts_ns,
                flags: FRAME_FLAG_KEYFRAME,
                capture_us: None,
                encode_us: None,
                coded: first_pkt.bytes,
            };
            out.send(MSG_VIDEO_FRAME, first_vf.encode());

            // The tablet shows the video as captured, so pen coordinates
            // turn with the video's rotation. That is not always the
            // output's rotation: the virtual display driver delivers a
            // rotated desktop upright.
            let m = running.monitor();
            let mapping = Mapping {
                target: (
                    m.desktop_coords.0,
                    m.desktop_coords.1,
                    m.width,
                    m.height,
                    running.frame_rotation_degrees(),
                ),
                vscreen: virtual_screen(),
            };
            match (&mapping_tx, reader.take()) {
                (Some(tx), _) => {
                    let _ = tx.send(mapping);
                }
                (None, Some(reader)) => {
                    let pen_backend = injector.lock().await.pen_backend();
                    notify(
                        &link.events,
                        SessionEvent::Connected {
                            peer: link.peer.clone(),
                            device_width: android.display_width,
                            device_height: android.display_height,
                            pen_backend,
                        },
                    )
                    .await;
                    let (tx, rx) = tokio::sync::watch::channel(mapping);
                    let tx = Arc::new(tx);
                    arrangement = Some(tokio::spawn(follow_arrangement(
                        m.device_name.clone(),
                        tx.clone(),
                    )));
                    mapping_tx = Some(tx);
                    dispatch = Some(tokio::spawn(read_loop(
                        reader,
                        out.clone(),
                        injector.clone(),
                        rx,
                        self.open_trace(android, mapping.target, mapping.vscreen),
                        idr_tx.clone(),
                        link.session_start,
                        self.cfg.disable_touch,
                        android.protocol_version,
                    )));
                }
                (None, None) => unreachable!("the reader is taken with the first stream"),
            }

            // This stream's pumps.
            let stop = Arc::new(tokio::sync::Notify::new());
            let stop_frames = Arc::new(AtomicBool::new(false));
            let mut frame_pump = tokio::task::spawn_blocking({
                let (queue, out, stats, stop, idr_tx) = (
                    queue.clone(),
                    out.clone(),
                    stats.clone(),
                    stop_frames.clone(),
                    idr_tx.clone(),
                );
                let motion = (
                    self.cfg.motion_idr_threshold_bytes,
                    self.cfg.motion_idr_min_interval,
                );
                move || frame_pump(queue, out, stats, stop, idr_tx, motion.0, motion.1)
            });
            let mut telemetry_pump = tokio::spawn(telemetry_pump(
                out.clone(),
                stats.clone(),
                queue.clone(),
                stop.clone(),
            ));
            let read = dispatch.as_mut().expect("the read loop runs");
            let mut pump_done = false;
            // `Err(why)`: the engine failed.
            let end: Result<Result<(), SessionError>, String> = loop {
                tokio::select! {
                    // The video pump only ends early when the engine died.
                    _ = &mut frame_pump, if !pump_done => {
                        pump_done = true;
                        if let Some(why) = running.failure() {
                            break Err(why);
                        }
                    }
                    r = &mut *read => break Ok(r.unwrap_or_else(|join_err| {
                        Err(SessionError::Io(std::io::Error::other(format!(
                            "read_loop join: {join_err}"
                        ))))
                    })),
                    _ = out.closed() => {
                        break Ok(Err(out.take_error().unwrap_or_else(|| {
                            SessionError::Io(std::io::ErrorKind::BrokenPipe.into())
                        })));
                    }
                    Some(()) = idr_rx.recv() => running.request_idr(),
                    _ = finish.wait() => {
                        eprintln!("[session] finish signal — ending the session");
                        break Ok(Ok(()));
                    }
                }
            };
            stop.notify_waiters();
            stop_frames.store(true, Ordering::Release);
            for pump in [&mut frame_pump, &mut telemetry_pump] {
                if pump.is_finished() {
                    continue;
                }
                // (A blocking frame pump can't be aborted; it sees the flag
                // within one pop timeout and is left to end on its own.)
                if tokio::time::timeout(Duration::from_millis(500), &mut *pump)
                    .await
                    .is_err()
                {
                    pump.abort();
                }
            }
            match end {
                Ok(r) => break r,
                Err(why) if !can_restart => {
                    eprintln!("[session] engine stopped: {why}");
                    break Err(SessionError::EngineStopped(why));
                }
                Err(why) if !restarts.allow() => {
                    eprintln!(
                        "[session] engine stopped: {why}; {MAX_RESTARTS} restarts in {RESTART_WINDOW:?} already, giving up"
                    );
                    break Err(SessionError::EngineStopped(why));
                }
                Err(why) => {
                    eprintln!("[session] engine stopped: {why}; starting a new stream");
                    if let Some(old) = engine.take() {
                        let _ = tokio::task::spawn_blocking(move || old.stop()).await;
                    }
                    match self.start_engine(link, finish, monitor, android).await {
                        None => break Ok(()),
                        Some(Err(e)) => break Err(e),
                        Some(Ok(e)) => *engine = Some(e),
                    }
                }
            }
        };

        // Stop the read loop before the injector goes: its Drop releases
        // held keys and buttons and lifts the pen while the target monitor
        // still exists. (A finished task must not be awaited again.)
        if let Some(mut read) = dispatch {
            if !read.is_finished() {
                read.abort();
                let _ = (&mut read).await;
            }
        }
        for task in [periodic_idr, arrangement].into_iter().flatten() {
            task.abort();
        }
        drop(injector);
        result
    }

    /// Screen-off mode: the handshake through `CLIENT_CONFIG`, then input
    /// only. No engine, no video or telemetry.
    async fn serve_input_only(
        self,
        link: &Link,
        reader: Box<dyn AsyncRead + Send + Unpin>,
        finish: &mut Finish,
        android: HelloAndroid,
    ) -> Result<(), SessionError> {
        debug_assert!(
            self.cfg.vdd.is_none(),
            "screen_off + VDD configured — service.rs should have gated this"
        );
        let out = &link.out;

        // The injector sets PER_MONITOR_AWARE_V2 process-wide; build it
        // before re-enumerating, or DXGI reports DIPs on scaled displays.
        let injector = Arc::new(Mutex::new(self.make_injector()?));
        {
            let mut inj = injector.lock().await;
            inj.set_pen_profile(self.cfg.pen_profile.clone());
            inj.set_release_bindings_on_leave(
                android.protocol_version >= CLIENT_PROTOCOL_REAL_LEAVE,
            );
        }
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
        let mapping = Mapping {
            target: (
                monitor.desktop_coords.0,
                monitor.desktop_coords.1,
                monitor.width,
                monitor.height,
                rotation_deg,
            ),
            vscreen: virtual_screen(),
        };
        let hello_pc = HelloPc {
            protocol_version: 0,
            width: monitor.width.min(u16::MAX as u32) as u16,
            height: monitor.height.min(u16::MAX as u32) as u16,
            codec: match self.cfg.codec {
                Codec::H264 => CODEC_H264,
                Codec::Hevc => CODEC_HEVC,
            },
            bitrate_bps: self.cfg.bitrate_bps,
            fps: self.cfg.fps.min(255) as u8,
        };
        out.send(MSG_HELLO_PC, hello_pc.encode());
        let mut cfg_flags = CLIENT_CFG_FLAG_SCREEN_OFF;
        if self.cfg.hud_enabled {
            cfg_flags |= CLIENT_CFG_FLAG_HUD;
        }
        out.send(
            MSG_CLIENT_CONFIG,
            ClientConfig { flags: cfg_flags }.encode(),
        );

        let pen_backend = injector.lock().await.pen_backend();
        notify(
            &link.events,
            SessionEvent::Connected {
                peer: link.peer.clone(),
                device_width: android.display_width,
                device_height: android.display_height,
                pen_backend,
            },
        )
        .await;

        // No engine: IDR requests go nowhere.
        let (idr_tx, _idr_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let trace = self.open_trace(&android, mapping.target, mapping.vscreen);
        let (tx, rx) = tokio::sync::watch::channel(mapping);
        let arrangement = AbortOnDrop(tokio::spawn(follow_arrangement(
            monitor.device_name.clone(),
            Arc::new(tx),
        )));
        let read = read_loop(
            reader,
            out.clone(),
            injector,
            rx,
            trace,
            idr_tx,
            link.session_start,
            self.cfg.disable_touch,
            android.protocol_version,
        );
        let _arrangement = arrangement;
        tokio::select! {
            r = read => r,
            _ = out.closed() => Err(out.take_error().unwrap_or_else(|| {
                SessionError::Io(std::io::ErrorKind::BrokenPipe.into())
            })),
            _ = finish.wait() => {
                eprintln!("[session] finish signal (screen_off) — ending the session");
                Ok(())
            }
        }
    }
}

/// What every stage of a connected session shares.
struct Link {
    out: Outbound,
    peer: String,
    events: Option<tokio::sync::mpsc::Sender<SessionEvent>>,
    session_start: Instant,
}

/// Where pen input lands: the target display (`x, y, w, h,
/// rotation_deg` in desktop pixels) and the virtual screen.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Mapping {
    target: (i32, i32, u32, u32, u32),
    vscreen: (i32, i32, u32, u32),
}

/// How often the display arrangement is checked.
const ARRANGEMENT_POLL: Duration = Duration::from_millis(500);

/// Follow the display arrangement. Moving a display or changing the
/// primary moves the target's desktop corner and the virtual screen
/// without a mode change, so the capture carries on and only the pen
/// mapping has to follow. (A mode or rotation change restarts the stream,
/// which sends a new mapping.)
async fn follow_arrangement(device: String, mapping: Arc<tokio::sync::watch::Sender<Mapping>>) {
    let mut tick = tokio::time::interval(ARRANGEMENT_POLL);
    loop {
        tick.tick().await;
        if mapping.is_closed() {
            return;
        }
        let Some((x, y)) = penflow_core::monitors::desktop_origin(&device) else {
            continue;
        };
        let vscreen = virtual_screen();
        mapping.send_if_modified(|m| {
            let moved = m.rearrange((x, y), vscreen);
            if moved {
                eprintln!(
                    "[session] display arrangement changed: {device} now at ({x}, {y}), virtual screen {vscreen:?}"
                );
            }
            moved
        });
    }
}

impl Mapping {
    /// Move the target to `origin` inside `vscreen`, keeping its size and
    /// rotation. `false` if nothing changed.
    fn rearrange(&mut self, origin: (i32, i32), vscreen: (i32, i32, u32, u32)) -> bool {
        if (self.target.0, self.target.1) == origin && self.vscreen == vscreen {
            return false;
        }
        (self.target.0, self.target.1) = origin;
        self.vscreen = vscreen;
        true
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Logs a repeating failure at most every few seconds, with a count of
/// the ones in between: a pen sample fails 120 times a second while, say,
/// the secure desktop is up.
#[derive(Default)]
struct ErrorLog {
    last: Option<Instant>,
    suppressed: u32,
}

impl ErrorLog {
    const EVERY: Duration = Duration::from_secs(5);

    fn report(&mut self, what: &str, e: &dyn std::fmt::Debug) {
        if self.last.is_some_and(|t| t.elapsed() < Self::EVERY) {
            self.suppressed += 1;
            return;
        }
        if self.suppressed > 0 {
            eprintln!(
                "[read_loop] {what} failed: {e:?} ({} more since the last report)",
                self.suppressed
            );
        } else {
            eprintln!("[read_loop] {what} failed: {e:?}");
        }
        self.last = Some(Instant::now());
        self.suppressed = 0;
    }
}

async fn notify(events: &Option<tokio::sync::mpsc::Sender<SessionEvent>>, ev: SessionEvent) {
    if let Some(tx) = events {
        let _ = tx.send(ev).await;
    }
}

/// The caller's request to wrap up (GUI Pause). Waiting is cancel-safe and
/// stays finished once it fired. A dropped sender counts as a request.
struct Finish {
    rx: Option<tokio::sync::oneshot::Receiver<()>>,
    done: bool,
}

impl Finish {
    fn new(rx: Option<tokio::sync::oneshot::Receiver<()>>) -> Self {
        Self { rx, done: false }
    }

    async fn wait(&mut self) {
        if self.done {
            return;
        }
        match self.rx.as_mut() {
            Some(rx) => {
                let _ = rx.await;
                self.done = true;
            }
            None => std::future::pending().await,
        }
    }

    /// Run one step unless the caller asks to finish first (`None`).
    async fn unless<T>(&mut self, step: impl Future<Output = T>) -> Option<T> {
        tokio::select! {
            r = step => Some(r),
            _ = self.wait() => None,
        }
    }
}

/// Codecs to try, best first: the configured one, then the other if the
/// tablet decodes it. A tablet that decodes only the other codec gets only
/// that one; caps of 0 (unknown) keep the configured codec.
fn codec_order(preferred: Codec, caps: u8) -> Vec<Codec> {
    let bit = |c: Codec| match c {
        Codec::H264 => CODEC_CAPS_H264,
        Codec::Hevc => CODEC_CAPS_HEVC,
    };
    let other = match preferred {
        Codec::Hevc => Codec::H264,
        Codec::H264 => Codec::Hevc,
    };
    let decodes = |c: Codec| caps & bit(c) != 0;
    match (caps == 0, decodes(preferred), decodes(other)) {
        (true, ..) => vec![preferred],
        (false, false, true) => vec![other],
        (false, _, true) => vec![preferred, other],
        _ => vec![preferred],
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

/// Moves packets from the engine's queue to the writer. Runs on its own
/// blocking thread for the whole stream (the queue blocks), and ends when
/// the queue closes (the engine stopped), the writer ends, or `stop` is set.
#[allow(clippy::too_many_arguments)]
fn frame_pump(
    queue: Arc<penflow_core::packet_queue::PacketQueue<EncodedPacket>>,
    out: Outbound,
    stats: Arc<Stats>,
    stop: Arc<AtomicBool>,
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
    while !stop.load(Ordering::Acquire) {
        let (pkt, gap) = match queue.pop_timeout_marked(Duration::from_millis(200)) {
            Some(p) => p,
            // Closed = the producer is gone for good (engine stopped or
            // failed); an open, empty queue just means no new frame yet.
            None if queue.stats().closed => return,
            None => continue,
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
                // The engine coalesces requests; re-ask now and then in
                // case one was swallowed by a pending IDR.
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
        // Waits while the previous frame is still waiting to be written;
        // meanwhile the packet queue drops and we resync above.
        if !out.video_blocking(vf.encode_message()) {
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

async fn telemetry_pump(
    out: Outbound,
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
                out.send(MSG_TELEMETRY, t.encode());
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
    errors: &mut ErrorLog,
) {
    if let Some(leave) = filter.flush() {
        inject_pen_event(injector, &leave, coords, vscreen, errors).await;
    }
}

async fn inject_pen_event(
    injector: &Mutex<InputInjector>,
    ev: &PenEvent,
    coords: &AffineTransform,
    vscreen: (i32, i32, u32, u32),
    errors: &mut ErrorLog,
) {
    let sample = pen_sample_from_event(ev, coords, vscreen);
    if let Err(e) = injector.lock().await.inject_pen(&sample) {
        errors.report("pen inject", &e);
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
    out: Outbound,
    injector: Arc<Mutex<InputInjector>>,
    mapping: tokio::sync::watch::Receiver<Mapping>,
    mut trace: Option<TraceWriter>,
    idr_tx: tokio::sync::mpsc::UnboundedSender<()>,
    session_start: Instant,
    disable_touch: bool,
    client_protocol: u8,
) -> Result<(), SessionError> {
    // Frames are read on their own task: `read_frame` is not cancel-safe, so
    // it can't sit in a `select!` next to the leave-filter timer.
    let (frame_tx, mut frame_rx) = tokio::sync::mpsc::channel(256);
    // The tablet sends a time-sync request every second, so a silent
    // connection is a dead one.
    let reader_task = tokio::spawn(async move {
        loop {
            let r = match tokio::time::timeout(READ_IDLE_TIMEOUT, read_frame(&mut reader)).await {
                Ok(r) => r.map_err(SessionError::from),
                Err(_) => Err(SessionError::ReadIdle(READ_IDLE_TIMEOUT)),
            };
            let end = r.is_err();
            if frame_tx.send(r).await.is_err() || end {
                break;
            }
        }
    });
    let _reader_guard = AbortOnDrop(reader_task);

    let (mut pen_errors, mut touch_errors) = (ErrorLog::default(), ErrorLog::default());
    let mut leave_filter = LeaveFilter::new();
    // Clients from protocol 1 on send only real proximity exits; older
    // ones also send the HOVER_EXIT before every touch-down, which the
    // filter holds back. PENFLOW_DISABLE_LEAVE_FILTER=1 turns it off for
    // A/B runs.
    let filter_leaves = client_protocol < CLIENT_PROTOCOL_REAL_LEAVE
        && std::env::var("PENFLOW_DISABLE_LEAVE_FILTER").as_deref() != Ok("1");
    loop {
        // A new stream, or a rearranged desktop, can move or turn the target.
        let Mapping { target, vscreen } = *mapping.borrow();
        let coords = AffineTransform::from_normalized_to_rect(
            target.0, target.1, target.2, target.3, target.4,
        );
        let deadline = leave_filter.deadline();
        let next = tokio::select! {
            r = frame_rx.recv() => r,
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now).into()),
                if deadline.is_some() =>
            {
                if let Some(leave) = leave_filter.flush() {
                    inject_pen_event(&injector, &leave, &coords, vscreen, &mut pen_errors).await;
                }
                continue;
            }
        };
        let (msg_id, payload) = match next {
            Some(Ok(v)) => v,
            Some(Err(SessionError::Protocol(penflow_protocol::ProtocolError::Io(e))))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
                ) =>
            {
                flush_leave(
                    &mut leave_filter,
                    &injector,
                    &coords,
                    vscreen,
                    &mut pen_errors,
                )
                .await;
                return Ok(());
            }
            Some(Err(e)) => {
                flush_leave(
                    &mut leave_filter,
                    &injector,
                    &coords,
                    vscreen,
                    &mut pen_errors,
                )
                .await;
                return Err(e);
            }
            None => {
                flush_leave(
                    &mut leave_filter,
                    &injector,
                    &coords,
                    vscreen,
                    &mut pen_errors,
                )
                .await;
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
                        inject_pen_event(&injector, &ev, &coords, vscreen, &mut pen_errors).await;
                    }
                } else {
                    inject_pen_event(&injector, &pe, &coords, vscreen, &mut pen_errors).await;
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
                        touch_errors.report("touch lift (disable_touch)", &e);
                    }
                    continue;
                }
                let snapshot = touch_points_from_event(&te, &coords);
                let mut inj = injector.lock().await;
                if let Err(e) = inj.inject_touch(&snapshot) {
                    touch_errors.report("touch inject", &e);
                }
            }
            MSG_TIME_SYNC_REQ => {
                let req = TimeSyncReq::decode(&payload)?;
                out.time_sync(req.android_t1_ns, session_start.elapsed().as_nanos() as i64);
            }
            MSG_REQUEST_IDR => {
                // Forward to run() which holds the engine.
                let _ = idr_tx.send(());
            }
            MSG_ANDROID_GOODBYE => {
                eprintln!("[read_loop] android sent goodbye");
                flush_leave(
                    &mut leave_filter,
                    &injector,
                    &coords,
                    vscreen,
                    &mut pen_errors,
                )
                .await;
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
    #[test]
    fn codecs_follow_what_the_tablet_decodes() {
        use super::codec_order;
        use penflow_core::encoder::Codec::{Hevc, H264};
        assert_eq!(codec_order(Hevc, 0b11), [Hevc, H264]);
        assert_eq!(codec_order(H264, 0b11), [H264, Hevc]);
        assert_eq!(codec_order(Hevc, 0b01), [H264]);
        assert_eq!(codec_order(Hevc, 0b10), [Hevc]);
        assert_eq!(codec_order(Hevc, 0), [Hevc]);
    }

    use super::*;

    /// Moving the display (or the primary) moves only the target's corner
    /// and the virtual screen; size and rotation stay with the stream.
    #[test]
    fn a_moved_display_moves_only_the_corner() {
        let mut m = Mapping {
            target: (0, 0, 2880, 1800, 90),
            vscreen: (0, 0, 4800, 1800),
        };
        assert!(!m.rearrange((0, 0), (0, 0, 4800, 1800)));
        assert!(m.rearrange((-2880, 0), (-2880, 0, 4800, 1800)));
        assert_eq!(m.target, (-2880, 0, 2880, 1800, 90));
        assert_eq!(m.vscreen, (-2880, 0, 4800, 1800));
        // The primary moved, not this display: only the virtual screen changes.
        assert!(m.rearrange((-2880, 0), (-2880, -200, 4800, 2000)));
        assert_eq!(m.target, (-2880, 0, 2880, 1800, 90));
    }

    /// A restart loop ends: the fourth failure within a minute is final.
    #[test]
    fn restarts_are_limited_per_minute() {
        let mut r = Restarts::default();
        assert!((0..MAX_RESTARTS).all(|_| r.allow()));
        assert!(!r.allow());
        // Restarts older than the window no longer count.
        for t in r.0.iter_mut() {
            *t -= RESTART_WINDOW + Duration::from_secs(1);
        }
        assert!(r.allow());
    }

    /// A closed packet queue (engine stopped or died) must end the video
    /// pump promptly; it used to spin on empty pops forever, so a dead
    /// capture thread looked like a frozen but "connected" session.
    #[tokio::test]
    async fn frame_pump_exits_when_queue_closes() {
        let queue = penflow_core::packet_queue::PacketQueue::<EncodedPacket>::new(4);
        let (out, _writer) = Outbound::spawn(Box::new(tokio::io::sink()), Instant::now());
        let (idr_tx, _idr_rx) = tokio::sync::mpsc::unbounded_channel();
        let pump = {
            let queue = queue.clone();
            tokio::task::spawn_blocking(move || {
                frame_pump(
                    queue,
                    out,
                    Arc::new(Stats::default()),
                    Arc::new(AtomicBool::new(false)),
                    idr_tx,
                    None,
                    Duration::from_millis(250),
                )
            })
        };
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
        let (out, writer) = Outbound::spawn(Box::new(client), Instant::now());
        let (idr_tx, mut idr_rx) = tokio::sync::mpsc::unbounded_channel();
        let pump = {
            let queue = queue.clone();
            tokio::task::spawn_blocking(move || {
                frame_pump(
                    queue,
                    out,
                    Arc::new(Stats::default()),
                    Arc::new(AtomicBool::new(false)),
                    idr_tx,
                    None,
                    Duration::from_millis(250),
                )
            })
        };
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
        // The pump held the last handle: the writer ends once it drains.
        writer.await.unwrap();
        let mut buf = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut server, &mut buf)
            .await
            .unwrap();
        assert_eq!(written_pts(&buf), vec![5, 6]);
    }
}
