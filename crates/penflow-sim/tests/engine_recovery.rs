//! A video session survives an engine failure: the PC starts a new stream
//! on the same connection, and the tablet gets a new `HELLO_PC` and
//! `VIDEO_CONFIG` followed by frames. Its own test binary, because the
//! fault switch fires once per process.

use std::sync::Arc;
use std::time::Duration;

use penflow_core::inject::binding::PenButtonProfile;
use penflow_core::inject::model::{InputSink, PenBackendKind, RecordingSink};
use penflow_protocol::{MSG_HELLO_PC, MSG_PC_GOODBYE, MSG_VIDEO_CONFIG, MSG_VIDEO_FRAME};
use penflow_sim::headless::{self, HeadlessOptions, InjectorChoice, VideoOptions};
use penflow_sim::tablet::{movink_hello_version, FakeTablet};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a desktop with a GPU encoder; run in the test VM or on a dev machine"]
async fn a_failed_engine_restarts_within_the_session() {
    // Panic the encode thread after its 30th packet.
    // SAFETY: set before anything in this process reads the environment.
    unsafe { std::env::set_var("PENFLOW_FAULT_PANIC_AFTER", "30") };
    let factory = penflow_core::d3d11::create_dxgi_factory().expect("factory");
    let wanted = std::env::var("PENFLOW_TEST_DISPLAY").ok();
    let monitor = penflow_core::monitors::enumerate(&factory)
        .expect("monitors")
        .into_iter()
        .find(|m| {
            m.attached_to_desktop
                && !m.adapter_is_software
                && wanted
                    .as_ref()
                    .is_none_or(|w| w.eq_ignore_ascii_case(&m.device_name))
        })
        .expect("attached display");
    let rec = RecordingSink::new();
    let h = headless::start(HeadlessOptions {
        monitor,
        profile: PenButtonProfile::default(),
        injector: InjectorChoice::Sink {
            backend: PenBackendKind::SyntheticPointer,
            make: Arc::new(move || Box::new(rec.clone()) as Box<dyn InputSink>),
        },
        input_trace: None,
        disable_touch: false,
        bind: "127.0.0.1:0".into(),
        video: Some(VideoOptions {
            codec: penflow_core::encoder::Codec::Hevc,
            fps: 60,
            bitrate_bps: 10_000_000,
        }),
    })
    .await
    .expect("start video session");
    let tab = FakeTablet::connect(h.addr, movink_hello_version(2))
        .await
        .unwrap();
    let count = |t: &FakeTablet, id: u8| t.received().iter().filter(|m| **m == id).count();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while count(&tab, MSG_VIDEO_CONFIG) < 2 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(count(&tab, MSG_VIDEO_CONFIG), 2, "no second stream");
    assert_eq!(count(&tab, MSG_HELLO_PC), 2);
    let before = count(&tab, MSG_VIDEO_FRAME);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let frames = count(&tab, MSG_VIDEO_FRAME) - before;
    println!("{frames} video frames in 2 s after the restart");
    assert!(frames >= 30, "only {frames} video frames after the restart");
    assert_eq!(count(&tab, MSG_PC_GOODBYE), 0);
    assert!(!h.task.is_finished(), "the session ended");
    tab.drop_connection().await;
    tokio::time::timeout(Duration::from_secs(5), h.task)
        .await
        .expect("session did not end")
        .expect("join")
        .expect("session result");
}
