//! Run a real `Session` on loopback TCP.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use penflow_core::inject::binding::PenButtonProfile;
use penflow_core::inject::model::{InputSink, OsAction, PenBackendKind};
use penflow_core::inject::win_ink::InputInjector;
use penflow_core::monitors::MonitorInfo;
use penflow_server::{InjectorFactory, Session, SessionConfig, SessionError, SessionEvent};
use penflow_transport::tcp::TcpTransport;
use penflow_transport::Transport;
use tokio::task::JoinHandle;

/// Which injector the session gets.
#[derive(Clone)]
pub enum InjectorChoice {
    /// Pure recording / printing sink with the given pen backend shape.
    Sink {
        backend: PenBackendKind,
        make: Arc<dyn Fn() -> Box<dyn InputSink> + Send + Sync>,
    },
    /// The production Win32 injector. Injects into the LIVE desktop; only
    /// for the test VM.
    Live,
}

/// Options for [`start`].
pub struct HeadlessOptions {
    pub monitor: MonitorInfo,
    pub profile: PenButtonProfile,
    pub injector: InjectorChoice,
    pub input_trace: Option<PathBuf>,
    pub disable_touch: bool,
    /// `127.0.0.1:0` for an ephemeral port.
    pub bind: String,
    /// `None`: screen-off session (input only). `Some`: a full session that
    /// captures `monitor` and streams it (needs a GPU with an encoder).
    pub video: Option<VideoOptions>,
}

/// Stream settings for a session with video.
#[derive(Clone, Copy, Debug)]
pub struct VideoOptions {
    pub codec: penflow_core::encoder::Codec,
    pub fps: u32,
    pub bitrate_bps: u32,
}

/// A running session.
pub struct Headless {
    pub addr: SocketAddr,
    pub events: tokio::sync::mpsc::Receiver<SessionEvent>,
    pub task: JoinHandle<Result<(), SessionError>>,
    pub finish: Option<tokio::sync::oneshot::Sender<()>>,
}

/// A synthetic target monitor at `(x, y)` sized `w x h`, for runs that must
/// not depend on the machine's real display layout.
pub fn fake_monitor(x: i32, y: i32, w: u32, h: u32) -> MonitorInfo {
    MonitorInfo {
        adapter_index: 0,
        adapter_luid: 0,
        adapter_name: "penflow-sim".into(),
        adapter_vendor_id: 0,
        adapter_device_id: 0,
        adapter_is_software: true,
        output_index_within_adapter: 0,
        device_name: "\\\\.\\PENFLOW-SIM".into(),
        width: w,
        height: h,
        desktop_coords: (x, y, x + w as i32, y + h as i32),
        rotation: 1,
        attached_to_desktop: false,
        looks_virtual: true,
    }
}

/// Bind the transport and start one session: screen-off (input only; no
/// capture, encoder or VDD) unless `opts.video` asks for streaming.
pub async fn start(opts: HeadlessOptions) -> std::io::Result<Headless> {
    let transport = TcpTransport::bind(&opts.bind).await?;
    let addr = transport.local_addr()?;
    let factory = match opts.injector {
        InjectorChoice::Live => None,
        InjectorChoice::Sink { backend, make } => Some(InjectorFactory(Arc::new(move || {
            Ok(InputInjector::with_sink(backend, make()))
        }))),
    };
    let mut cfg = SessionConfig {
        monitor: opts.monitor,
        screen_off: opts.video.is_none(),
        hud_enabled: false,
        disable_touch: opts.disable_touch,
        pen_profile: opts.profile,
        injector_factory: factory,
        input_trace: opts.input_trace,
        ..SessionConfig::default()
    };
    if let Some(v) = opts.video {
        cfg.codec = v.codec;
        cfg.fps = v.fps;
        cfg.bitrate_bps = v.bitrate_bps;
    }
    let (ev_tx, ev_rx) = tokio::sync::mpsc::channel(16);
    let (fin_tx, fin_rx) = tokio::sync::oneshot::channel();
    let transport: Arc<dyn Transport> = Arc::new(transport);
    let task = tokio::spawn(Session::new(cfg).run(transport, Some(ev_tx), Some(fin_rx)));
    Ok(Headless {
        addr,
        events: ev_rx,
        task,
        finish: Some(fin_tx),
    })
}

/// Sink that prints each action as it happens (CLI `serve`).
pub struct PrintingSink;

impl InputSink for PrintingSink {
    fn apply(&mut self, a: &OsAction) -> penflow_core::EngineResult<()> {
        println!("{}", crate::describe(a));
        Ok(())
    }
}
