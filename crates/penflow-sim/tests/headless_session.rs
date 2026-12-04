//! End-to-end: fake tablet → loopback TCP → real `Session` (screen-off) →
//! real input pipeline → recording sink. Never touches the live desktop.

use std::sync::Arc;
use std::time::Duration;

use penflow_core::inject::binding::{Binding, MouseButtonKind, PenButtonProfile};
use penflow_core::inject::model::{InputSink, OsAction, PenBackendKind, RecordingSink};
use penflow_protocol::{MSG_CLIENT_CONFIG, MSG_HELLO_PC};
use penflow_sim::headless::{self, fake_monitor, HeadlessOptions, InjectorChoice};
use penflow_sim::tablet::{movink_hello, phase, FakeTablet};
use penflow_sim::{replay, script, still_held, trace};

fn profile_middle() -> PenButtonProfile {
    PenButtonProfile {
        barrel_1: Binding::MouseButton(MouseButtonKind::Middle),
        barrel_2: Binding::None,
        tertiary: Binding::None,
        tip_threshold: 0.0,
    }
}

fn temp_path(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("penflow-sim-{}-{name}", std::process::id()))
}

async fn start(
    backend: PenBackendKind,
    profile: PenButtonProfile,
    trace: Option<std::path::PathBuf>,
) -> (headless::Headless, RecordingSink) {
    let rec = RecordingSink::new();
    let r2 = rec.clone();
    let h = headless::start(HeadlessOptions {
        monitor: fake_monitor(100, 50, 1000, 500),
        profile,
        injector: InjectorChoice::Sink {
            backend,
            make: Arc::new(move || Box::new(r2.clone()) as Box<dyn InputSink>),
        },
        input_trace: trace,
        disable_touch: false,
        bind: "127.0.0.1:0".into(),
        video: None,
    })
    .await
    .expect("start headless session");
    (h, rec)
}

async fn finish(h: headless::Headless) {
    tokio::time::timeout(Duration::from_secs(5), h.task)
        .await
        .expect("session did not end")
        .expect("join")
        .expect("session result");
}

/// Unplugging the tablet while a barrel button bound to the middle mouse
/// button is held must not leave the middle button down (issue #49).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abrupt_disconnect_releases_held_mouse_button() {
    let (h, rec) = start(PenBackendKind::SyntheticPointer, profile_middle(), None).await;
    let mut tab = FakeTablet::connect(h.addr, movink_hello()).await.unwrap();
    assert!(
        tab.wait_for(MSG_CLIENT_CONFIG, Duration::from_secs(5))
            .await
    );
    tab.pen(phase::HOVER, 0.5, 0.5, 0.0, 0, 0, (0.0, 0.0))
        .await
        .unwrap();
    tab.pen(phase::HOVER, 0.5, 0.5, 0.0, 1, 0, (0.0, 0.0))
        .await
        .unwrap();
    tab.pen(phase::DOWN, 0.5, 0.5, 0.4, 1, 0, (0.0, 0.0))
        .await
        .unwrap();
    tab.drop_connection().await;
    finish(h).await;

    let actions = rec.actions();
    assert!(actions.contains(&OsAction::MouseButton {
        kind: MouseButtonKind::Middle,
        down: true
    }));
    assert_eq!(still_held(&actions), Vec::<String>::new(), "{actions:#?}");
    // Normalized (0.5, 0.5) on a 1000x500 monitor at (100, 50).
    assert!(actions
        .iter()
        .any(|a| matches!(a, OsAction::SyntheticPen(f) if (f.x, f.y) == (600, 300))));
    // Teardown lifted the pen out of range.
    let last_pen = actions
        .iter()
        .rev()
        .find_map(|a| match a {
            OsAction::SyntheticPen(f) => Some(*f),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        last_pen.flags.0 & windows::Win32::UI::Input::Pointer::POINTER_FLAG_INRANGE.0,
        0
    );
}

/// A trace recorded by a live session replays offline to the identical
/// action stream — the property that makes user-recorded traces useful.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recorded_trace_replays_identically() {
    let path = temp_path("trace.jsonl");
    let (h, rec) = start(
        PenBackendKind::VMulti,
        PenButtonProfile::default(),
        Some(path.clone()),
    )
    .await;
    let tab = FakeTablet::connect(h.addr, movink_hello()).await.unwrap();
    assert!(tab.wait_for(MSG_HELLO_PC, Duration::from_secs(5)).await);
    let steps = script::parse(
        r#"[
          {"pen": "hover", "x": 0.2, "y": 0.2},
          {"pen": "hover", "x": 0.2, "y": 0.2, "buttons": 1},
          {"stroke": [[0.2, 0.2], [0.8, 0.6]], "steps": 8, "p": 0.7, "buttons": 1, "interval_ms": 1},
          {"pen": "hover", "x": 0.8, "y": 0.6, "buttons": 4},
          {"pen": "leave", "x": 0.8, "y": 0.6},
          {"touch": [[1, 0.1, 0.1], [2, 0.9, 0.9]]},
          {"touch": [[2, 0.85, 0.9]]},
          {"touch": []},
          {"goodbye": true}
        ]"#,
    )
    .unwrap();
    script::play(tab, &steps).await.unwrap();
    finish(h).await;
    let live = rec.actions();

    let t = trace::load(&path).expect("trace written");
    let _ = std::fs::remove_file(&path);
    assert_eq!(t.header.tablet, (2880, 1800));
    assert_eq!(t.header.target, (100, 50, 1000, 500, 0));
    let offline = replay::replay_offline(
        &t,
        PenButtonProfile::default(),
        PenBackendKind::VMulti,
        false,
    )
    .unwrap();
    assert_eq!(offline.all_actions(), live);
    assert_eq!(still_held(&live), Vec::<String>::new());
}

/// The session enables "release bindings on leave" only for clients that
/// announce CLIENT_PROTOCOL_REAL_LEAVE. The pen really leaves here (the down
/// comes well after the leave grace period, so the leave filter passes the
/// leave on): a version-0 client keeps the tap binding held across it, a
/// version-1 client releases and re-presses it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leave_release_is_gated_on_client_version() {
    use penflow_sim::tablet::movink_hello_version;
    use windows::Win32::UI::Input::KeyboardAndMouse::VK_E;
    for (version, expect_taps) in [(0u8, 1usize), (1u8, 2usize)] {
        let tap_e = PenButtonProfile {
            barrel_1: Binding::None,
            barrel_2: Binding::None,
            tertiary: Binding::KeyTap(VK_E),
            tip_threshold: 0.0,
        };
        let (h, rec) = start(PenBackendKind::VMulti, tap_e, None).await;
        let mut tab = FakeTablet::connect(h.addr, movink_hello_version(version))
            .await
            .unwrap();
        assert!(
            tab.wait_for(MSG_CLIENT_CONFIG, Duration::from_secs(5))
                .await
        );
        for (ph, b) in [
            (phase::HOVER, 4),
            (phase::LEAVE, 4),
            (phase::DOWN, 4),
            (phase::UP, 4),
        ] {
            tab.pen(ph, 0.5, 0.5, 0.3, b, 0, (0.0, 0.0)).await.unwrap();
            if ph == phase::LEAVE {
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        }
        tab.goodbye().await.unwrap();
        finish(h).await;
        let taps = rec
            .actions()
            .iter()
            .filter(|a| matches!(a, OsAction::Key { vk, down: true } if *vk == VK_E))
            .count();
        assert_eq!(taps, expect_taps, "client protocol version {version}");
    }
}

/// An old (version-0) client sends `leave` immediately before every
/// touch-down. The server's leave filter must swallow it, so Windows sees
/// hover → down on the same pointer instead of a proximity exit and a new
/// pen arriving tip-down (issue #48).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn synthesized_leave_before_down_never_reaches_windows() {
    use penflow_sim::tablet::movink_hello_version;
    let (h, rec) = start(
        PenBackendKind::SyntheticPointer,
        PenButtonProfile::default(),
        None,
    )
    .await;
    let mut tab = FakeTablet::connect(h.addr, movink_hello_version(0))
        .await
        .unwrap();
    assert!(
        tab.wait_for(MSG_CLIENT_CONFIG, Duration::from_secs(5))
            .await
    );
    for _ in 0..3 {
        for (ph, p) in [
            (phase::HOVER, 0.0),
            (phase::LEAVE, 0.0),
            (phase::DOWN, 0.5),
            (phase::MOVE, 0.5),
            (phase::UP, 0.0),
        ] {
            tab.pen(ph, 0.5, 0.5, p, 0, 0, (0.0, 0.0)).await.unwrap();
        }
    }
    // A real exit at the end is still delivered (after the grace period).
    tab.pen(phase::LEAVE, 0.5, 0.5, 0.0, 0, 0, (0.0, 0.0))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    tab.goodbye().await.unwrap();
    finish(h).await;

    let inrange = windows::Win32::UI::Input::Pointer::POINTER_FLAG_INRANGE.0;
    let new = windows::Win32::UI::Input::Pointer::POINTER_FLAG_NEW.0;
    let frames: Vec<_> = rec
        .actions()
        .iter()
        .filter_map(|a| match a {
            OsAction::SyntheticPen(f) => Some(f.flags.0),
            _ => None,
        })
        .collect();
    let out_of_range = frames.iter().filter(|f| *f & inrange == 0).count();
    let arrivals = frames.iter().filter(|f| *f & new != 0).count();
    assert_eq!(
        out_of_range, 1,
        "only the final real exit leaves range: {frames:x?}"
    );
    assert_eq!(arrivals, 1, "the pen arrives once: {frames:x?}");
}

/// A client that connects and never says HELLO is let go after the HELLO
/// timeout, and Pause while waiting for a connection ends the session at
/// once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silent_clients_and_pause_end_the_session() {
    let (h, _rec) = start(PenBackendKind::SyntheticPointer, profile_middle(), None).await;
    let _silent = tokio::net::TcpStream::connect(h.addr).await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(8), h.task)
        .await
        .expect("session kept waiting for HELLO")
        .expect("join");
    assert!(
        matches!(result, Err(penflow_server::SessionError::HelloTimeout(_))),
        "{result:?}"
    );

    let (mut h, _rec) = start(PenBackendKind::SyntheticPointer, profile_middle(), None).await;
    h.finish.take().unwrap().send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(1), h.task)
        .await
        .expect("Pause while accepting did not end the session")
        .expect("join")
        .expect("session result");
}

/// A full session with video: the fake tablet gets the stream config and a
/// steady flow of video frames. Captures the first attached display (in
/// the test VM that needs the Windows.Graphics.Capture fallback, which the
/// log shows as `[capture] ... switching to Windows.Graphics.Capture`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a desktop with a GPU encoder; run in the test VM or on a dev machine"]
async fn video_session_streams_frames() {
    use penflow_protocol::{MSG_VIDEO_CONFIG, MSG_VIDEO_FRAME};
    use penflow_sim::headless::VideoOptions;
    let factory = penflow_core::d3d11::create_dxgi_factory().expect("factory");
    // PENFLOW_TEST_DISPLAY=\\.\DISPLAYn picks the display (e.g. the virtual
    // one); otherwise the first attached one.
    let wanted = std::env::var("PENFLOW_TEST_DISPLAY").ok();
    let monitor = penflow_core::monitors::enumerate(&factory)
        .expect("monitors")
        .into_iter()
        .find(|m| {
            m.attached_to_desktop
                && !m.adapter_is_software
                && wanted
                    .as_ref()
                    .map_or(true, |w| w.eq_ignore_ascii_case(&m.device_name))
        })
        .expect("attached display");
    let rec = RecordingSink::new();
    let r2 = rec.clone();
    let h = headless::start(HeadlessOptions {
        monitor,
        profile: profile_middle(),
        injector: InjectorChoice::Sink {
            backend: PenBackendKind::SyntheticPointer,
            make: Arc::new(move || Box::new(r2.clone()) as Box<dyn InputSink>),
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
    let tab = FakeTablet::connect(h.addr, movink_hello()).await.unwrap();
    assert!(
        tab.wait_for(MSG_VIDEO_CONFIG, Duration::from_secs(10))
            .await
    );
    assert!(tab.wait_for(MSG_VIDEO_FRAME, Duration::from_secs(5)).await);
    let count = |t: &FakeTablet| {
        t.received()
            .iter()
            .filter(|id| **id == MSG_VIDEO_FRAME)
            .count()
    };
    let before = count(&tab);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let frames = count(&tab) - before;
    println!("{frames} video frames in 2 s");
    assert!(frames >= 30, "only {frames} video frames in 2 s");
    tab.drop_connection().await;
    finish(h).await;
}
