//! Pure input state machine: pen samples / touch snapshots in, a list of
//! OS-level actions out.
//!
//! Everything that *decides* what Windows should see lives here; nothing in
//! this module calls Win32. `win_ink::InputInjector` pairs an `InputModel`
//! with an [`InputSink`] that executes the actions (`Win32Sink` for real,
//! [`RecordingSink`] for tests and headless sessions).
//!
//! Why the split: every pen-button / proximity / eraser bug we have seen is a
//! state-machine bug, and before this module the state machine was welded to
//! `SendInput` / `InjectSyntheticPointerInput`, so the only way to exercise it
//! was to inject into the live desktop. Here a test feeds a scripted sample
//! sequence and asserts the exact action list.
//!
//! Coordinates in [`OsAction`] are desktop pixels (primary monitor's top-left
//! = (0, 0)), i.e. the same space as [`PenSample::x`]. The Win32 sink owns the
//! conversion to the kernel's virtual-screen-bbox-relative space.

use std::collections::{BTreeMap, BTreeSet};

use windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY;
use windows::Win32::UI::Input::Pointer::{
    POINTER_FLAGS, POINTER_FLAG_DOWN, POINTER_FLAG_FIRSTBUTTON, POINTER_FLAG_INCONTACT,
    POINTER_FLAG_INRANGE, POINTER_FLAG_NEW, POINTER_FLAG_PRIMARY, POINTER_FLAG_UP,
    POINTER_FLAG_UPDATE,
};

use crate::error::EngineResult;

use super::binding::{Binding, MouseButtonKind, PenButtonProfile};
use super::vmulti::VMultiPenSample;
use super::{PenSample, TouchPoint};

/// Which device carries the pen position / pressure stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PenBackendKind {
    /// `InjectSyntheticPointerInput` on a `PT_PEN` synthetic device.
    SyntheticPointer,
    /// VMulti virtual HID digitizer reports.
    VMulti,
}

impl std::fmt::Display for PenBackendKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::SyntheticPointer => "synthetic pen",
            Self::VMulti => "VMulti",
        })
    }
}

/// One synthetic-pointer pen frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyntheticPenFrame {
    pub x: i32,
    pub y: i32,
    pub flags: POINTER_FLAGS,
    /// `[0, 1024]`, the `POINTER_PEN_INFO.pressure` range.
    pub pressure: u32,
    pub tilt_x: i32,
    pub tilt_y: i32,
    /// `PEN_FLAG_INVERTED` (eraser end / eraser toggle).
    pub inverted: bool,
}

/// One contact inside a synthetic-touch injection batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchFrame {
    pub id: u32,
    pub x: i32,
    pub y: i32,
    pub flags: POINTER_FLAGS,
}

/// One thing the OS should be told. Ordered: a sink must apply a batch
/// front to back.
#[derive(Clone, Debug, PartialEq)]
pub enum OsAction {
    /// `SendInput` keyboard event.
    Key { vk: VIRTUAL_KEY, down: bool },
    /// `SendInput` absolute mouse move (desktop pixels).
    MouseMove { x: i32, y: i32 },
    /// `SendInput` mouse button event.
    MouseButton { kind: MouseButtonKind, down: bool },
    /// `InjectSyntheticPointerInput` on the pen device.
    SyntheticPen(SyntheticPenFrame),
    /// One VMulti HID report.
    VMultiPen(VMultiPenSample),
    /// `InjectSyntheticPointerInput` on the touch device (one batch).
    SyntheticTouch(Vec<TouchFrame>),
}

/// Executes [`OsAction`]s.
pub trait InputSink: Send {
    fn apply(&mut self, action: &OsAction) -> EngineResult<()>;

    /// The pen device the sink can deliver to now, when it knows; asked
    /// after a pen frame failed (VMulti may have gone away).
    fn pen_backend(&self) -> Option<PenBackendKind> {
        None
    }
}

/// Sink that only records. Clone the handle before boxing the sink to read
/// the log back.
#[derive(Clone, Default)]
pub struct RecordingSink {
    log: std::sync::Arc<std::sync::Mutex<Vec<OsAction>>>,
}

impl RecordingSink {
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot of everything applied so far.
    pub fn actions(&self) -> Vec<OsAction> {
        self.log.lock().unwrap().clone()
    }

    /// Drain the log.
    pub fn take(&self) -> Vec<OsAction> {
        std::mem::take(&mut *self.log.lock().unwrap())
    }
}

impl InputSink for RecordingSink {
    fn apply(&mut self, action: &OsAction) -> EngineResult<()> {
        self.log.lock().unwrap().push(action.clone());
        Ok(())
    }
}

/// Contacts injected per touch frame at most (the touch device's size).
pub const MAX_TOUCH_CONTACTS: usize = 10;

/// Touch state saved before a batch, to roll back if it is rejected:
/// contacts down and the primary one.
pub type SavedTouch = (BTreeMap<u32, (i32, i32)>, Option<u32>);

/// The state machine.
#[derive(Clone, Debug)]
pub struct InputModel {
    backend: PenBackendKind,

    // pen proximity / contact / eraser
    last_pen_eraser: bool,
    last_pen_in_range: bool,
    last_pen_in_contact: bool,
    /// Last emitted pen position, for synthesising a terminal frame.
    last_pen_sample: Option<PenSample>,

    // pen buttons
    pen_profile: PenButtonProfile,
    last_pen_buttons: u8,
    pen_eraser_sticky: bool,

    /// Release held bindings when the pen leaves proximity. Only safe when
    /// the client's `leave` is a real leave (protocol version >= 1); older
    /// clients send `leave` before every touch-down.
    release_on_leave: bool,

    // touch
    last_touch_pos: BTreeMap<u32, (i32, i32)>,
    /// The gesture's first contact while it stays down; Windows treats a
    /// primary flag that moves to another finger as a new gesture.
    touch_primary: Option<u32>,
}

/// Pointer-lifecycle part of the pen state, restorable after a failed
/// injection so the next sample re-introduces the pointer.
#[derive(Clone, Copy, Debug)]
pub struct PenLifecycle {
    in_range: bool,
    in_contact: bool,
    eraser: bool,
    sample: Option<PenSample>,
}

impl InputModel {
    pub fn new(backend: PenBackendKind) -> Self {
        Self {
            backend,
            last_pen_eraser: false,
            last_pen_in_range: false,
            last_pen_in_contact: false,
            last_pen_sample: None,
            pen_profile: PenButtonProfile::default(),
            last_pen_buttons: 0,
            pen_eraser_sticky: false,
            release_on_leave: false,
            last_touch_pos: BTreeMap::new(),
            touch_primary: None,
        }
    }

    pub fn backend(&self) -> PenBackendKind {
        self.backend
    }

    /// Carry on with another pen device. The pen re-enters on the next
    /// sample, as after a failed injection.
    pub fn set_backend(&mut self, backend: PenBackendKind) {
        self.backend = backend;
        self.last_pen_in_range = false;
        self.last_pen_in_contact = false;
        self.last_pen_eraser = false;
    }

    pub fn pen_profile(&self) -> &PenButtonProfile {
        &self.pen_profile
    }

    /// Barrel bits whose binding is currently "held" from the OS's view.
    pub fn held_pen_buttons(&self) -> u8 {
        self.last_pen_buttons
    }

    pub fn pen_in_range(&self) -> bool {
        self.last_pen_in_range
    }

    /// See the `release_on_leave` field.
    pub fn set_release_on_leave(&mut self, on: bool) {
        self.release_on_leave = on;
    }

    /// Snapshot of the pointer lifecycle (not the buttons).
    pub fn pen_lifecycle(&self) -> PenLifecycle {
        PenLifecycle {
            in_range: self.last_pen_in_range,
            in_contact: self.last_pen_in_contact,
            eraser: self.last_pen_eraser,
            sample: self.last_pen_sample,
        }
    }

    /// Roll the pointer lifecycle back after the OS rejected a pen frame, so
    /// the next sample is computed against what Windows actually knows
    /// (and re-sends NEW / DOWN) instead of an UPDATE for a pointer that
    /// never arrived. Button state is deliberately not rolled back.
    pub fn restore_pen_lifecycle(&mut self, l: PenLifecycle) {
        self.last_pen_in_range = l.in_range;
        self.last_pen_in_contact = l.in_contact;
        self.last_pen_eraser = l.eraser;
        self.last_pen_sample = l.sample;
    }

    /// Snapshot of the touch contacts the OS has been told about.
    pub fn touch_state(&self) -> SavedTouch {
        (self.last_touch_pos.clone(), self.touch_primary)
    }

    /// Roll touch state back after a rejected touch batch.
    pub fn restore_touch_state(&mut self, s: SavedTouch) {
        (self.last_touch_pos, self.touch_primary) = s;
    }

    pub fn pen_in_contact(&self) -> bool {
        self.last_pen_in_contact
    }

    /// Replace the binding profile, releasing whatever the old profile holds.
    pub fn set_pen_profile(&mut self, profile: PenButtonProfile) -> Vec<OsAction> {
        let mut out = Vec::new();
        self.release_held_buttons(&mut out);
        self.pen_profile = profile;
        out
    }

    /// One pen sample.
    pub fn pen(&mut self, sample: &PenSample) -> Vec<OsAction> {
        let mut out = Vec::new();
        self.dispatch_pen_buttons(sample, &mut out);

        let effective_eraser = sample.eraser || self.pen_eraser_sticky;
        match self.backend {
            PenBackendKind::VMulti => {
                // HID reports are a continuous truth stream; the class
                // driver handles eraser transitions itself.
                out.push(OsAction::VMultiPen(vmulti_report(sample, effective_eraser)));
            }
            PenBackendKind::SyntheticPointer => {
                // Flip-then-flush (HANDOFF §1.5): when the eraser state
                // changes while in range, emit one out-of-range frame with
                // the OLD eraser state first.
                if effective_eraser != self.last_pen_eraser && self.last_pen_in_range {
                    let mut flush = *sample;
                    flush.in_range = false;
                    flush.in_contact = false;
                    flush.pressure = 0.0;
                    self.push_synthetic_pen(&flush, self.last_pen_eraser, &mut out);
                    // The flush retired the pointer, so the real frame must
                    // re-introduce it (NEW, plus DOWN if in contact).
                    self.last_pen_in_range = false;
                    self.last_pen_in_contact = false;
                }
                self.push_synthetic_pen(sample, effective_eraser, &mut out);
            }
        }

        self.last_pen_eraser = effective_eraser;
        self.last_pen_in_range = sample.in_range;
        self.last_pen_in_contact = sample.in_contact;
        self.last_pen_sample = Some(*sample);
        out
    }

    /// One multi-touch snapshot (only the contacts currently down).
    pub fn touch(&mut self, snapshot: &[TouchPoint]) -> Vec<OsAction> {
        if snapshot.is_empty() && self.last_touch_pos.is_empty() {
            return Vec::new();
        }
        // A touch device takes at most MAX_TOUCH_CONTACTS per injection.
        let snapshot = &snapshot[..snapshot.len().min(MAX_TOUCH_CONTACTS)];
        if self.last_touch_pos.is_empty() {
            self.touch_primary = snapshot.first().map(|tp| tp.id);
        }
        let mut frames = Vec::new();
        let mut current_ids = BTreeSet::new();
        for tp in snapshot {
            current_ids.insert(tp.id);
            let was_down = self.last_touch_pos.contains_key(&tp.id);
            let mut flags =
                POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_FIRSTBUTTON;
            if was_down {
                flags |= POINTER_FLAG_UPDATE;
            } else {
                flags |= POINTER_FLAG_NEW | POINTER_FLAG_DOWN;
            }
            if self.touch_primary == Some(tp.id) {
                flags |= POINTER_FLAG_PRIMARY;
            }
            frames.push(TouchFrame {
                id: tp.id,
                x: tp.x,
                y: tp.y,
                flags,
            });
        }
        for (id, (x, y)) in &self.last_touch_pos {
            if !current_ids.contains(id) {
                let primary = if self.touch_primary == Some(*id) {
                    POINTER_FLAG_PRIMARY
                } else {
                    POINTER_FLAGS(0)
                };
                frames.push(TouchFrame {
                    id: *id,
                    x: *x,
                    y: *y,
                    flags: POINTER_FLAG_UP | primary,
                });
            }
        }
        self.last_touch_pos.clear();
        for tp in snapshot {
            self.last_touch_pos.insert(tp.id, (tp.x, tp.y));
        }
        // Once the first finger lifts, the rest of the gesture has no
        // primary contact.
        if !current_ids.contains(&self.touch_primary.unwrap_or(u32::MAX)) {
            self.touch_primary = None;
        }
        if frames.is_empty() {
            return Vec::new();
        }
        vec![OsAction::SyntheticTouch(frames)]
    }

    /// Everything needed to leave the OS with nothing held: binding keys /
    /// mouse buttons released, pen lifted out of range, touches lifted.
    /// Called when a session ends for any reason.
    pub fn release_all(&mut self) -> Vec<OsAction> {
        let mut out = Vec::new();
        self.release_held_buttons(&mut out);
        if self.last_pen_in_range {
            if let Some(last) = self.last_pen_sample {
                let mut leave = last;
                leave.in_range = false;
                leave.in_contact = false;
                leave.pressure = 0.0;
                leave.buttons = 0;
                out.extend(self.pen(&leave));
            }
        }
        out.extend(self.touch(&[]));
        out
    }

    // ------------------------------------------------------------------

    fn binding(&self, slot: u8) -> &Binding {
        match slot {
            0 => &self.pen_profile.barrel_1,
            1 => &self.pen_profile.barrel_2,
            _ => &self.pen_profile.tertiary,
        }
    }

    fn release_held_buttons(&mut self, out: &mut Vec<OsAction>) {
        let held = self.last_pen_buttons;
        for slot in 0u8..3 {
            if held & (1 << slot) == 0 {
                continue;
            }
            release_binding(self.binding(slot), out);
        }
        self.last_pen_buttons = 0;
    }

    /// Edge-triggered binding dispatch for the three barrel buttons.
    fn dispatch_pen_buttons(&mut self, sample: &PenSample, out: &mut Vec<OsAction>) {
        // Out of proximity nothing more arrives until the pen comes back,
        // so a binding still held here would stay held for that whole time
        // (issue #49). Treat leave as "all buttons up"; if the button is
        // still pressed when the pen returns, the rising edge presses again.
        let now_bits = if sample.in_range || !self.release_on_leave {
            sample.buttons
        } else {
            0
        };
        let prev = self.last_pen_buttons;
        let pressed_now = !prev & now_bits;
        let released_now = prev & !now_bits;

        let sync_mouse_to_pen = (0u8..3).any(|slot| {
            let mask = 1u8 << slot;
            matches!(self.binding(slot), Binding::MouseButton(_))
                && (now_bits & mask != 0 || released_now & mask != 0)
        });
        if sync_mouse_to_pen {
            out.push(OsAction::MouseMove {
                x: sample.x,
                y: sample.y,
            });
        }

        for slot in 0u8..3 {
            let mask = 1u8 << slot;
            if pressed_now & mask != 0 {
                match self.binding(slot).clone() {
                    Binding::None => {}
                    Binding::KeyTap(vk) => {
                        out.push(OsAction::Key { vk, down: true });
                        out.push(OsAction::Key { vk, down: false });
                    }
                    Binding::KeyHold(keys) => {
                        for vk in keys {
                            out.push(OsAction::Key { vk, down: true });
                        }
                    }
                    Binding::KeyChord(keys) => {
                        for vk in &keys {
                            out.push(OsAction::Key {
                                vk: *vk,
                                down: true,
                            });
                        }
                        for vk in keys.iter().rev() {
                            out.push(OsAction::Key {
                                vk: *vk,
                                down: false,
                            });
                        }
                    }
                    Binding::MouseButton(kind) => {
                        out.push(OsAction::MouseButton { kind, down: true })
                    }
                    Binding::EraserToggle => {
                        self.pen_eraser_sticky = !self.pen_eraser_sticky;
                    }
                }
            }
            if released_now & mask != 0 {
                release_binding(self.binding(slot), out);
            }
        }

        self.last_pen_buttons = now_bits;
    }

    fn push_synthetic_pen(&self, sample: &PenSample, eraser: bool, out: &mut Vec<OsAction>) {
        // Neither previous nor new state in range → nothing to synthesise
        // (the Win32 API rejects a frame with neither INRANGE nor UP/DOWN).
        if !self.last_pen_in_range && !sample.in_range {
            return;
        }
        out.push(OsAction::SyntheticPen(SyntheticPenFrame {
            x: sample.x,
            y: sample.y,
            flags: pen_pointer_flags(
                self.last_pen_in_range,
                self.last_pen_in_contact,
                sample.in_range,
                sample.in_contact,
            ),
            pressure: (sample.pressure.clamp(0.0, 1.0) * 1024.0).round() as u32,
            tilt_x: sample.tilt_x_deg.clamp(-90, 90),
            tilt_y: sample.tilt_y_deg.clamp(-90, 90),
            inverted: eraser,
        }));
    }
}

fn release_binding(binding: &Binding, out: &mut Vec<OsAction>) {
    match binding {
        Binding::KeyHold(keys) => {
            // Reverse order: Ctrl+Shift releases Shift first.
            for vk in keys.iter().rev() {
                out.push(OsAction::Key {
                    vk: *vk,
                    down: false,
                });
            }
        }
        Binding::MouseButton(kind) => out.push(OsAction::MouseButton {
            kind: *kind,
            down: false,
        }),
        _ => {}
    }
}

fn vmulti_report(sample: &PenSample, eraser: bool) -> VMultiPenSample {
    VMultiPenSample {
        x: sample.x_logical,
        y: sample.y_logical,
        pressure: (sample.pressure.clamp(0.0, 1.0) * 16383.0).round() as u16,
        tilt_x_deg: sample.tilt_x_deg.clamp(-90, 90) as i8,
        tilt_y_deg: sample.tilt_y_deg.clamp(-90, 90) as i8,
        tip_down: sample.in_contact,
        // Barrel actions come only from the binding profile; forwarding the
        // raw bit also fired the native HID barrel (right-click) on top.
        barrel: false,
        eraser,
        inverted: eraser,
        in_range: sample.in_range,
    }
}

#[cfg(test)]
#[path = "model_tests.rs"]
mod tests;

/// Pointer-flag set for a pen frame given previous and current
/// `(in_range, in_contact)`.
///
/// PRIMARY is always set: it is what makes the OS promote the pointer to
/// legacy mouse messages and drive the system cursor (single pen device,
/// `maxCount=1`).
pub fn pen_pointer_flags(
    was_in_range: bool,
    was_in_contact: bool,
    in_range: bool,
    in_contact: bool,
) -> POINTER_FLAGS {
    if !in_range {
        return POINTER_FLAG_UP | POINTER_FLAG_PRIMARY;
    }
    let mut flags = POINTER_FLAG_INRANGE | POINTER_FLAG_PRIMARY;
    if !was_in_range {
        flags |= POINTER_FLAG_NEW;
    }
    if in_contact {
        flags |= POINTER_FLAG_INCONTACT | POINTER_FLAG_FIRSTBUTTON;
        if was_in_contact {
            flags |= POINTER_FLAG_UPDATE;
        } else {
            flags |= POINTER_FLAG_DOWN;
        }
    } else if was_in_contact {
        flags |= POINTER_FLAG_UP;
    } else {
        flags |= POINTER_FLAG_UPDATE;
    }
    flags
}
