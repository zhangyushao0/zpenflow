//! Scenario tests for [`InputModel`] / [`InputInjector`].
//!
//! Each test scripts a pen/touch sequence the way the Android client would
//! send it and asserts the exact OS action stream. Bug reproductions are
//! named after the issue they cover.

use windows::Win32::UI::Input::KeyboardAndMouse::{VK_CONTROL, VK_E, VK_SHIFT, VK_SPACE};
use windows::Win32::UI::Input::Pointer::{
    POINTER_FLAGS, POINTER_FLAG_DOWN, POINTER_FLAG_INCONTACT, POINTER_FLAG_INRANGE,
    POINTER_FLAG_NEW, POINTER_FLAG_UP,
};

use super::*;
use crate::error::EngineError;
use crate::inject::binding::{Binding, MouseButtonKind, PenButtonProfile};
use crate::inject::win_ink::InputInjector;
use crate::inject::{PenSample, TouchPoint, TouchState};

// ---------------------------------------------------------------- helpers

/// Wire-level pen sample builder mirroring `session::read_loop`'s mapping
/// from Android phases (0 hover, 1 down, 2 move, 3 up, 4 leave).
fn sample(phase: u8, x: i32, y: i32, pressure: f32, buttons: u8) -> PenSample {
    PenSample {
        x,
        y,
        x_logical: x as u16,
        y_logical: y as u16,
        pressure,
        tilt_x_deg: 0,
        tilt_y_deg: 0,
        in_range: phase != 4,
        in_contact: matches!(phase, 1 | 2),
        eraser: false,
        buttons,
        captured_at: None,
    }
}
fn hover(x: i32, y: i32, buttons: u8) -> PenSample {
    sample(0, x, y, 0.0, buttons)
}
fn down(x: i32, y: i32, buttons: u8) -> PenSample {
    sample(1, x, y, 0.5, buttons)
}
fn moved(x: i32, y: i32, buttons: u8) -> PenSample {
    sample(2, x, y, 0.5, buttons)
}
fn up(x: i32, y: i32, buttons: u8) -> PenSample {
    sample(3, x, y, 0.0, buttons)
}
fn leave(x: i32, y: i32, buttons: u8) -> PenSample {
    sample(4, x, y, 0.0, buttons)
}

fn profile(b1: Binding, b2: Binding, b3: Binding) -> PenButtonProfile {
    PenButtonProfile {
        barrel_1: b1,
        barrel_2: b2,
        tertiary: b3,
        tip_threshold: 0.0,
    }
}

/// Model for a client whose `leave` is a real proximity exit (protocol >= 1).
fn model_with_real_leave(backend: PenBackendKind, p: PenButtonProfile) -> InputModel {
    let mut m = model_with(backend, p);
    m.set_release_on_leave(true);
    m
}

fn model_with(backend: PenBackendKind, p: PenButtonProfile) -> InputModel {
    let mut m = InputModel::new(backend);
    assert!(m.set_pen_profile(p).is_empty());
    m
}

/// Only the non-pen-frame actions (keys / mouse), for binding assertions.
fn input_actions(actions: &[OsAction]) -> Vec<OsAction> {
    actions
        .iter()
        .filter(|a| {
            matches!(
                a,
                OsAction::Key { .. } | OsAction::MouseButton { .. } | OsAction::MouseMove { .. }
            )
        })
        .cloned()
        .collect()
}

fn key(vk: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY, down: bool) -> OsAction {
    OsAction::Key { vk, down }
}
fn mbtn(kind: MouseButtonKind, down: bool) -> OsAction {
    OsAction::MouseButton { kind, down }
}

fn pen_frames(actions: &[OsAction]) -> Vec<SyntheticPenFrame> {
    actions
        .iter()
        .filter_map(|a| match a {
            OsAction::SyntheticPen(f) => Some(*f),
            _ => None,
        })
        .collect()
}

fn has(flags: POINTER_FLAGS, f: POINTER_FLAGS) -> bool {
    flags & f != POINTER_FLAGS(0)
}

/// Keys and mouse buttons that end up held after replaying `actions`.
fn still_held(actions: &[OsAction]) -> Vec<String> {
    use std::collections::BTreeSet;
    let mut held = BTreeSet::new();
    for a in actions {
        match a {
            OsAction::Key { vk, down } => {
                let k = format!("key:{}", vk.0);
                if *down {
                    held.insert(k);
                } else {
                    held.remove(&k);
                }
            }
            OsAction::MouseButton { kind, down } => {
                let k = format!("mouse:{kind:?}");
                if *down {
                    held.insert(k);
                } else {
                    held.remove(&k);
                }
            }
            _ => {}
        }
    }
    held.into_iter().collect()
}

fn run(m: &mut InputModel, seq: &[PenSample]) -> Vec<OsAction> {
    seq.iter().flat_map(|s| m.pen(s)).collect()
}

// ------------------------------------------------- existing behaviour

#[test]
fn key_hold_presses_on_rising_edge_and_releases_in_reverse() {
    let mut m = model_with(
        PenBackendKind::VMulti,
        profile(
            Binding::KeyHold(vec![VK_CONTROL, VK_SHIFT]),
            Binding::None,
            Binding::None,
        ),
    );
    let a = run(
        &mut m,
        &[hover(10, 10, 0), hover(10, 10, 1), hover(11, 10, 1)],
    );
    assert_eq!(
        input_actions(&a),
        vec![key(VK_CONTROL, true), key(VK_SHIFT, true)]
    );
    let a = run(&mut m, &[hover(12, 10, 0)]);
    assert_eq!(
        input_actions(&a),
        vec![key(VK_SHIFT, false), key(VK_CONTROL, false)]
    );
}

#[test]
fn key_tap_fires_once_per_press() {
    let mut m = model_with(
        PenBackendKind::VMulti,
        profile(Binding::None, Binding::None, Binding::KeyTap(VK_E)),
    );
    let a = run(
        &mut m,
        &[hover(0, 0, 0b100), hover(0, 0, 0b100), hover(0, 0, 0)],
    );
    assert_eq!(input_actions(&a), vec![key(VK_E, true), key(VK_E, false)]);
}

#[test]
fn mouse_button_binding_moves_cursor_to_pen_then_clicks() {
    let mut m = model_with(
        PenBackendKind::VMulti,
        profile(
            Binding::MouseButton(MouseButtonKind::Middle),
            Binding::None,
            Binding::None,
        ),
    );
    let a = run(&mut m, &[hover(5, 6, 1)]);
    assert_eq!(
        input_actions(&a),
        vec![
            OsAction::MouseMove { x: 5, y: 6 },
            mbtn(MouseButtonKind::Middle, true)
        ]
    );
    let a = run(&mut m, &[hover(7, 8, 0)]);
    assert_eq!(
        input_actions(&a),
        vec![
            OsAction::MouseMove { x: 7, y: 8 },
            mbtn(MouseButtonKind::Middle, false)
        ]
    );
}

#[test]
fn vmulti_report_never_carries_native_barrel_bit() {
    let mut m = model_with(
        PenBackendKind::VMulti,
        profile(Binding::None, Binding::None, Binding::None),
    );
    for a in run(&mut m, &[hover(0, 0, 1), down(0, 0, 1), moved(1, 1, 3)]) {
        if let OsAction::VMultiPen(r) = a {
            assert!(!r.barrel, "native barrel bit would add a right-click");
        }
    }
}

#[test]
fn synthetic_stroke_emits_new_down_update_up() {
    let mut m = model_with(
        PenBackendKind::SyntheticPointer,
        profile(Binding::None, Binding::None, Binding::None),
    );
    let f = pen_frames(&run(
        &mut m,
        &[
            hover(0, 0, 0),
            down(1, 1, 0),
            moved(2, 2, 0),
            up(2, 2, 0),
            leave(2, 2, 0),
        ],
    ));
    assert_eq!(f.len(), 5);
    assert!(has(f[0].flags, POINTER_FLAG_NEW));
    assert!(has(f[1].flags, POINTER_FLAG_DOWN));
    assert!(has(f[2].flags, POINTER_FLAG_INCONTACT));
    assert!(has(f[3].flags, POINTER_FLAG_UP) && has(f[3].flags, POINTER_FLAG_INRANGE));
    assert!(has(f[4].flags, POINTER_FLAG_UP) && !has(f[4].flags, POINTER_FLAG_INRANGE));
}

#[test]
fn touch_snapshots_diff_into_down_update_up() {
    let mut m = InputModel::new(PenBackendKind::VMulti);
    let tp = |id, x| TouchPoint {
        id,
        x,
        y: 0,
        state: TouchState::Update,
    };
    let a = m.touch(&[tp(1, 0)]);
    let b = m.touch(&[tp(1, 1), tp(2, 5)]);
    let c = m.touch(&[]);
    let frames = |v: Vec<OsAction>| match v.as_slice() {
        [OsAction::SyntheticTouch(f)] => f.clone(),
        other => panic!("expected one touch batch, got {other:?}"),
    };
    let (a, b, c) = (frames(a), frames(b), frames(c));
    assert!(has(a[0].flags, POINTER_FLAG_DOWN));
    assert!(!has(b[0].flags, POINTER_FLAG_DOWN) && has(b[1].flags, POINTER_FLAG_DOWN));
    assert_eq!(c.len(), 2);
    assert!(c.iter().all(|f| has(f.flags, POINTER_FLAG_UP)));
    assert!(m.touch(&[]).is_empty());
}

/// The gesture's first finger stays primary while it is down; when it
/// lifts, no other finger takes over (Windows would see a new gesture), and
/// the next gesture's first finger is primary again.
#[test]
fn the_first_finger_stays_primary_for_the_gesture() {
    use windows::Win32::UI::Input::Pointer::POINTER_FLAG_PRIMARY;
    let mut m = InputModel::new(PenBackendKind::VMulti);
    let tp = |id| TouchPoint {
        id,
        x: 0,
        y: 0,
        state: TouchState::Update,
    };
    let primary = |v: Vec<OsAction>| -> Vec<u32> {
        match v.as_slice() {
            [OsAction::SyntheticTouch(f)] => f
                .iter()
                .filter(|f| has(f.flags, POINTER_FLAG_PRIMARY))
                .map(|f| f.id)
                .collect(),
            other => panic!("expected one touch batch, got {other:?}"),
        }
    };
    assert_eq!(primary(m.touch(&[tp(7)])), [7]);
    // A second finger listed first doesn't take the primary flag.
    assert_eq!(primary(m.touch(&[tp(3), tp(7)])), [7]);
    // The first finger lifts (its up keeps the flag); nobody takes over.
    assert_eq!(primary(m.touch(&[tp(3)])), [7]);
    assert_eq!(primary(m.touch(&[tp(3), tp(4)])), Vec::<u32>::new());
    m.touch(&[]);
    assert_eq!(primary(m.touch(&[tp(4)])), [4]);
}

/// More contacts than the touch device takes are not injected.
#[test]
fn touch_batches_are_capped_at_the_device_size() {
    let mut m = InputModel::new(PenBackendKind::VMulti);
    let many: Vec<TouchPoint> = (0..12)
        .map(|id| TouchPoint {
            id,
            x: 0,
            y: 0,
            state: TouchState::Update,
        })
        .collect();
    match m.touch(&many).as_slice() {
        [OsAction::SyntheticTouch(f)] => assert_eq!(f.len(), MAX_TOUCH_CONTACTS),
        other => panic!("expected one touch batch, got {other:?}"),
    }
}

// ------------------------------------------------- bug reproductions

/// Issue #49 ("held indefinitely"): the session ends — USB unplugged, app
/// paused, tablet asleep — while a barrel button is held. Whatever the
/// binding pressed must be released, otherwise Windows keeps Ctrl / the
/// middle button down until the user physically presses it again.
#[test]
fn issue49_session_end_releases_held_bindings() {
    for binding in [
        Binding::KeyHold(vec![VK_CONTROL]),
        Binding::MouseButton(MouseButtonKind::Middle),
    ] {
        let rec = RecordingSink::new();
        let mut inj = InputInjector::with_sink(PenBackendKind::VMulti, Box::new(rec.clone()));
        inj.set_pen_profile(profile(binding.clone(), Binding::None, Binding::None));
        inj.inject_pen(&hover(1, 1, 0)).unwrap();
        inj.inject_pen(&down(1, 1, 1)).unwrap();
        drop(inj); // session teardown
        assert_eq!(
            still_held(&rec.actions()),
            Vec::<String>::new(),
            "binding {binding:?} left held after session end"
        );
    }
}

/// Issue #49: the pen leaves proximity while the button is still held
/// (Android keeps the button bit on HOVER_EXIT, or the user lets go of the
/// button only after lifting the pen away). Nothing more arrives until the
/// pen comes back, so the middle button stays down the whole time.
#[test]
fn issue49_leaving_proximity_releases_held_bindings() {
    let mut m = model_with_real_leave(
        PenBackendKind::VMulti,
        profile(
            Binding::MouseButton(MouseButtonKind::Middle),
            Binding::KeyHold(vec![VK_SPACE]),
            Binding::None,
        ),
    );
    let a = run(
        &mut m,
        &[hover(0, 0, 0), hover(0, 0, 0b11), leave(0, 0, 0b11)],
    );
    assert_eq!(still_held(&a), Vec::<String>::new());
    // Coming back with the button still pressed presses it again.
    let b = run(&mut m, &[hover(0, 0, 0b01)]);
    assert_eq!(
        still_held(&[a, b].concat()),
        vec!["mouse:Middle".to_string()]
    );
}

/// A sink error (e.g. `SendInput` blocked by UIPI while an elevated window
/// is focused) used to abort the batch before `last_pen_buttons` was
/// updated: the next sample re-sent the press, and a failed release was
/// never retried. State must advance regardless of delivery.
#[test]
fn sink_failure_does_not_desync_button_state() {
    struct FailFirstMouse {
        failed: bool,
        log: RecordingSink,
    }
    impl InputSink for FailFirstMouse {
        fn apply(&mut self, a: &OsAction) -> crate::error::EngineResult<()> {
            if matches!(a, OsAction::MouseButton { .. }) && !self.failed {
                self.failed = true;
                return Err(EngineError::Win32(windows::core::Error::empty()));
            }
            self.log.apply(a)
        }
    }
    let log = RecordingSink::new();
    let mut inj = InputInjector::with_sink(
        PenBackendKind::VMulti,
        Box::new(FailFirstMouse {
            failed: false,
            log: log.clone(),
        }),
    );
    inj.set_pen_profile(profile(
        Binding::MouseButton(MouseButtonKind::Right),
        Binding::None,
        Binding::None,
    ));
    assert!(inj.inject_pen(&hover(0, 0, 1)).is_err());
    inj.inject_pen(&hover(1, 0, 1)).unwrap();
    inj.inject_pen(&hover(2, 0, 0)).unwrap();
    let downs = log
        .actions()
        .iter()
        .filter(|a| matches!(a, OsAction::MouseButton { down: true, .. }))
        .count();
    assert_eq!(downs, 0, "press must not be re-sent on the next sample");
    // The pen frames after the failed click still went out.
    assert_eq!(
        log.actions()
            .iter()
            .filter(|a| matches!(a, OsAction::VMultiPen(_)))
            .count(),
        3
    );
}

/// Synthetic-pointer path: an eraser toggle while in range emits a flush
/// frame that takes the pointer out of range (UP, no INRANGE). The real
/// frame right after it must therefore re-introduce the pointer (NEW, and
/// DOWN if in contact). Computing its flags from the pre-flush state sent an
/// UPDATE for a pointer Windows had just retired, so the pen went dead
/// until it physically left proximity.
#[test]
fn eraser_flush_reintroduces_pointer() {
    let mut m = model_with(
        PenBackendKind::SyntheticPointer,
        profile(Binding::EraserToggle, Binding::None, Binding::None),
    );
    run(&mut m, &[hover(0, 0, 0), down(0, 0, 0)]);
    let f = pen_frames(&m.pen(&moved(1, 1, 1))); // toggle mid-stroke
    assert_eq!(f.len(), 2, "flush + real frame");
    assert!(!has(f[0].flags, POINTER_FLAG_INRANGE) && !f[0].inverted);
    assert!(f[1].inverted);
    assert!(
        has(f[1].flags, POINTER_FLAG_NEW) && has(f[1].flags, POINTER_FLAG_DOWN),
        "frame after flush has flags {:#x}",
        f[1].flags.0
    );
}

#[test]
fn release_all_lifts_pen_and_touch() {
    let mut m = model_with(
        PenBackendKind::SyntheticPointer,
        profile(
            Binding::KeyHold(vec![VK_CONTROL]),
            Binding::None,
            Binding::None,
        ),
    );
    let mut log = run(&mut m, &[hover(0, 0, 0), down(3, 4, 1)]);
    log.extend(m.touch(&[TouchPoint {
        id: 7,
        x: 0,
        y: 0,
        state: TouchState::Update,
    }]));
    let r = m.release_all();
    log.extend(r.clone());
    assert_eq!(still_held(&log), Vec::<String>::new());
    let last_pen = pen_frames(&r).pop().expect("pen leave frame");
    assert!(!has(last_pen.flags, POINTER_FLAG_INRANGE));
    assert!(r
        .iter()
        .any(|a| matches!(a, OsAction::SyntheticTouch(f) if f.iter().all(|t| has(t.flags, POINTER_FLAG_UP)))));
    assert!(!m.pen_in_range() && !m.pen_in_contact());
    assert!(m.release_all().is_empty(), "idempotent");
}

/// Version-0 Android clients send `leave` before every touch-down. With a
/// barrel button held across that, releasing on leave would re-fire tap /
/// chord / eraser-toggle bindings on every stroke, so for them the old
/// behaviour (buttons follow the wire bits) is kept.
#[test]
fn old_client_leave_before_down_does_not_refire_bindings() {
    let mut m = model_with(
        PenBackendKind::VMulti,
        profile(Binding::None, Binding::None, Binding::KeyTap(VK_E)),
    );
    let a = run(
        &mut m,
        &[
            hover(0, 0, 0b100),
            leave(0, 0, 0b100), // HOVER_EXIT right before DOWN
            down(0, 0, 0b100),
            up(0, 0, 0b100),
            leave(0, 0, 0b100),
            down(1, 1, 0b100),
        ],
    );
    assert_eq!(input_actions(&a), vec![key(VK_E, true), key(VK_E, false)]);
}

/// A rejected pointer frame (secure desktop, UAC prompt) must not advance
/// the pointer lifecycle: the next sample has to re-introduce the pointer
/// with NEW / DOWN instead of an UPDATE Windows never heard about.
#[test]
fn rejected_pen_frame_is_retried_as_new_pointer() {
    struct RejectFirstPen {
        rejected: bool,
        log: RecordingSink,
    }
    impl InputSink for RejectFirstPen {
        fn apply(&mut self, a: &OsAction) -> crate::error::EngineResult<()> {
            if matches!(a, OsAction::SyntheticPen(_)) && !self.rejected {
                self.rejected = true;
                return Err(EngineError::Win32(windows::core::Error::empty()));
            }
            self.log.apply(a)
        }
    }
    let log = RecordingSink::new();
    let mut inj = InputInjector::with_sink(
        PenBackendKind::SyntheticPointer,
        Box::new(RejectFirstPen {
            rejected: false,
            log: log.clone(),
        }),
    );
    assert!(inj.inject_pen(&down(0, 0, 0)).is_err());
    inj.inject_pen(&moved(1, 1, 0)).unwrap();
    let f = pen_frames(&log.actions());
    assert_eq!(f.len(), 1);
    assert!(
        has(f[0].flags, POINTER_FLAG_NEW) && has(f[0].flags, POINTER_FLAG_DOWN),
        "flags {:#x}",
        f[0].flags.0
    );
}

/// VMulti going away mid-session (driver disabled) moves the pen to the
/// synthetic pointer; the sample that failed is delivered there, as a new
/// pointer.
#[test]
fn a_lost_vmulti_falls_back_to_the_synthetic_pen() {
    struct NoVMulti(RecordingSink);
    impl InputSink for NoVMulti {
        fn apply(&mut self, a: &OsAction) -> crate::error::EngineResult<()> {
            if matches!(a, OsAction::VMultiPen(_)) {
                return Err(EngineError::Win32(windows::core::Error::empty()));
            }
            self.0.apply(a)
        }
        fn pen_backend(&self) -> Option<PenBackendKind> {
            Some(PenBackendKind::SyntheticPointer)
        }
    }
    let log = RecordingSink::new();
    let mut inj = InputInjector::with_sink(PenBackendKind::VMulti, Box::new(NoVMulti(log.clone())));
    inj.inject_pen(&down(5, 5, 0)).unwrap();
    assert_eq!(inj.pen_backend(), PenBackendKind::SyntheticPointer);
    let f = pen_frames(&log.actions());
    assert_eq!(f.len(), 1);
    assert!(has(f[0].flags, POINTER_FLAG_NEW) && has(f[0].flags, POINTER_FLAG_DOWN));
}

#[test]
fn rejected_touch_batch_is_retried_as_down() {
    struct RejectFirstTouch(bool, RecordingSink);
    impl InputSink for RejectFirstTouch {
        fn apply(&mut self, a: &OsAction) -> crate::error::EngineResult<()> {
            if matches!(a, OsAction::SyntheticTouch(_)) && !self.0 {
                self.0 = true;
                return Err(EngineError::Win32(windows::core::Error::empty()));
            }
            self.1.apply(a)
        }
    }
    let log = RecordingSink::new();
    let mut inj = InputInjector::with_sink(
        PenBackendKind::VMulti,
        Box::new(RejectFirstTouch(false, log.clone())),
    );
    let tp = |x| TouchPoint {
        id: 3,
        x,
        y: 0,
        state: TouchState::Update,
    };
    assert!(inj.inject_touch(&[tp(0)]).is_err());
    inj.inject_touch(&[tp(1)]).unwrap();
    match log.actions().as_slice() {
        [OsAction::SyntheticTouch(f)] => assert!(has(f[0].flags, POINTER_FLAG_DOWN)),
        other => panic!("{other:?}"),
    }
}
