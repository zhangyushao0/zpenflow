//! Unified pen + touch injection via Win32 synthetic pointer devices.
//!
//! Replaces the earlier `Windows.UI.Input.Preview.Injection.InputInjector`
//! WinRT wrapper. The downstream effect is identical — Windows kernel
//! routes synthetic pointer events to Windows Ink-aware apps the same way
//! whether they originated from the WinRT wrapper or from a direct
//! `InjectSyntheticPointerInput` call. We moved off WinRT because that
//! layer was opaque about how it interpreted `PixelLocation` in 3+ monitor
//! topologies (issue #3 reproducer: VDD's pen offset proportional to a
//! third monitor's position in the virtual desktop).
//!
//! Coordinate-space note (issue #16): MSDN documents
//! `POINTER_INFO.ptPixelLocation` as virtual-desktop pixels — primary
//! monitor's top-left = (0, 0), with negative coords allowed for monitors
//! above/left of primary. The kernel synthetic-pointer router does NOT
//! follow this convention: it treats `ptPixelLocation` as offset from the
//! **virtual-screen bounding box** (i.e., from
//! `(SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN)`). When the topology has any
//! monitor extending above or left of primary, the two spaces differ by
//! exactly that origin, and pen strokes land the same delta away from the
//! pen tip (issue #16: 4K monitor taller than primary → primary's `top` is
//! negative in DXGI coords → injected coords land ~3 cm above the physical
//! touch on the VDD). We translate primary-relative → bbox-relative inside
//! `virtual_screen_origin()`.
//!
//! Wave-2 packaging note carried forward: `CreateSyntheticPointerDevice` is
//! a documented user32 export with no `inputInjectionBrokered` capability
//! requirement (that was a WinRT-side restriction). It works in unpackaged
//! and packaged Win32 processes alike, as long as the process is not under
//! a Service-context isolation that strips access to the active console
//! session's input subsystem.

use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Controls::{
    CreateSyntheticPointerDevice, DestroySyntheticPointerDevice, HSYNTHETICPOINTERDEVICE,
    POINTER_FEEDBACK_DEFAULT, POINTER_TYPE_INFO, POINTER_TYPE_INFO_0,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_KEYUP, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};
use windows::Win32::UI::Input::Pointer::{
    InjectSyntheticPointerInput, POINTER_FLAGS, POINTER_INFO, POINTER_PEN_INFO, POINTER_TOUCH_INFO,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, PEN_FLAG_INVERTED, PEN_MASK_PRESSURE, PEN_MASK_TILT_X, PEN_MASK_TILT_Y,
    PT_PEN, PT_TOUCH, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    TOUCH_MASK_NONE,
};

use crate::error::{EngineError, EngineResult};

use super::binding::{MouseButtonKind, PenButtonProfile};
use super::model::{
    InputModel, InputSink, OsAction, PenBackendKind, SyntheticPenFrame, TouchFrame,
};
use super::vmulti::VMultiPen;
use super::{PenSample, TouchPoint};

/// Multi-touch device capacity: the kernel caps practical injection at
/// MAX_TOUCH_COUNT=10, plenty for the MovinkPad's 10-finger panel.
const MAX_TOUCH_CONTACTS: u32 = super::model::MAX_TOUCH_CONTACTS as u32;

/// Pen + touch injector: the pure [`InputModel`] decides what the OS should
/// see, an [`InputSink`] delivers it. Production uses [`Win32Sink`]; tests
/// and headless sessions use [`super::model::RecordingSink`] via
/// [`InputInjector::with_sink`].
pub struct InputInjector {
    model: InputModel,
    sink: Box<dyn InputSink>,
}

impl InputInjector {
    /// Build the production injector: Win32 synthetic pointer devices for
    /// pen (max 1) and touch (max 10), plus VMulti for the pen stream when
    /// the driver is installed. Sets `PER_MONITOR_AWARE_V2` process-wide so
    /// injected pixel coordinates are physical pixels, not DIPs.
    pub fn new() -> EngineResult<Self> {
        let sink = Win32Sink::new()?;
        let backend = if sink.vmulti.is_some() {
            PenBackendKind::VMulti
        } else {
            PenBackendKind::SyntheticPointer
        };
        Ok(Self::with_sink(backend, Box::new(sink)))
    }

    /// Injector over an arbitrary sink (tests, headless sessions, replay).
    pub fn with_sink(backend: PenBackendKind, sink: Box<dyn InputSink>) -> Self {
        Self {
            model: InputModel::new(backend),
            sink,
        }
    }

    /// The device pen samples go to.
    pub fn pen_backend(&self) -> PenBackendKind {
        self.model.backend()
    }

    /// Read-only view of the state machine (tests / diagnostics).
    pub fn model(&self) -> &InputModel {
        &self.model
    }

    /// Replace the active pen-button binding profile. Anything held by the
    /// previous profile is released first so it can't get stuck.
    pub fn set_pen_profile(&mut self, profile: PenButtonProfile) {
        let actions = self.model.set_pen_profile(profile);
        let _ = self.apply(&actions);
    }

    /// Release held bindings when the pen leaves proximity. Enable only for
    /// clients whose `leave` is a real leave
    /// (`penflow_protocol::CLIENT_PROTOCOL_REAL_LEAVE`).
    pub fn set_release_bindings_on_leave(&mut self, on: bool) {
        self.model.set_release_on_leave(on);
    }

    /// Inject one pen sample (binding dispatch first, then the pen frame).
    pub fn inject_pen(&mut self, sample: &PenSample) -> EngineResult<()> {
        let before = self.model.pen_lifecycle();
        let actions = self.model.pen(sample);
        let (res, pointer_failed) = self.apply_tracked(&actions);
        if !pointer_failed {
            return res;
        }
        self.model.restore_pen_lifecycle(before);
        // The pen device went away for good (VMulti uninstalled or
        // disabled): carry on with the one that is left.
        match self.sink.pen_backend() {
            Some(now) if now != self.model.backend() => {
                eprintln!(
                    "[inject] {} is gone; pen input continues on the {now}",
                    self.model.backend()
                );
                self.model.set_backend(now);
                let actions = self.model.pen(sample);
                self.apply(&actions)
            }
            _ => res,
        }
    }

    /// Inject a multi-touch snapshot (contacts currently down).
    pub fn inject_touch(&mut self, snapshot: &[TouchPoint]) -> EngineResult<()> {
        let before = self.model.touch_state();
        let actions = self.model.touch(snapshot);
        let (res, pointer_failed) = self.apply_tracked(&actions);
        if pointer_failed {
            self.model.restore_touch_state(before);
        }
        res
    }

    fn apply(&mut self, actions: &[OsAction]) -> EngineResult<()> {
        self.apply_tracked(actions).0
    }

    /// Apply a batch front to back. Every action is attempted even if an
    /// earlier one fails (a failed key-down must not swallow the pen frame
    /// that follows it). Returns the first error and whether a pointer
    /// frame (pen / touch / VMulti report) was among the failures.
    fn apply_tracked(&mut self, actions: &[OsAction]) -> (EngineResult<()>, bool) {
        let mut first_err = None;
        let mut pointer_failed = false;
        for a in actions {
            if let Err(e) = self.sink.apply(a) {
                pointer_failed |= matches!(
                    a,
                    OsAction::SyntheticPen(_)
                        | OsAction::SyntheticTouch(_)
                        | OsAction::VMultiPen(_)
                );
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        (
            match first_err {
                Some(e) => Err(e),
                None => Ok(()),
            },
            pointer_failed,
        )
    }
}

impl Drop for InputInjector {
    /// Session teardown for any reason (disconnect, pause, error): leave
    /// nothing held. Without this a barrel button held at disconnect kept
    /// Ctrl / the middle mouse button down system-wide (issue #49).
    fn drop(&mut self) {
        let actions = self.model.release_all();
        if let Err(e) = self.apply(&actions) {
            eprintln!("[inject] release on teardown failed: {e:?}");
        }
    }
}

/// Executes [`OsAction`]s against the live Windows input stack.
pub struct Win32Sink {
    /// `CreateSyntheticPointerDevice(PT_PEN, 1, …)`, created on first use:
    /// with VMulti it is never needed.
    pen_device: Option<HSYNTHETICPOINTERDEVICE>,
    /// `CreateSyntheticPointerDevice(PT_TOUCH, MAX_TOUCH_CONTACTS, …)`.
    touch_device: HSYNTHETICPOINTERDEVICE,
    /// VMulti virtual digitizer (issue #23). `None` when the driver is not
    /// installed; the model then emits synthetic-pointer pen frames.
    vmulti: Option<VMultiPen>,
}

// SAFETY: synthetic pointer device handles are usable from any thread once
// created; calls are serialised through the session's `Mutex<InputInjector>`.
unsafe impl Send for Win32Sink {}

impl Win32Sink {
    pub fn new() -> EngineResult<Self> {
        // Process-wide; idempotent. If the host already chose a different
        // DPI mode we inherit it; `Engine::start` enumerates monitors under
        // the same context so input/output spaces stay consistent.
        let _ =
            unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };

        let touch_device = unsafe {
            CreateSyntheticPointerDevice(PT_TOUCH, MAX_TOUCH_CONTACTS, POINTER_FEEDBACK_DEFAULT)
                .map_err(EngineError::from)?
        };

        // PENFLOW_DISABLE_VMULTI=1 forces the synthetic-pointer path even
        // when the driver is installed (testing the no-VMulti setup).
        let vmulti = match if std::env::var("PENFLOW_DISABLE_VMULTI").as_deref() == Ok("1") {
            Err(super::vmulti::VMultiError::NotFound)
        } else {
            VMultiPen::open()
        } {
            Ok(v) => {
                eprintln!("[inject] VMulti HID digitizer found — using VMulti path for pen");
                Some(v)
            }
            Err(e @ super::vmulti::VMultiError::Rejected(_)) => {
                eprintln!(
                    "[inject] VMulti probe: {e}. Another tablet driver (Huion / Gaomon) installed \
                     its own VMulti; Penflow's isn't running. Using InjectSyntheticPointerInput for pen"
                );
                None
            }
            Err(e) => {
                eprintln!(
                    "[inject] VMulti probe: {e}; falling back to InjectSyntheticPointerInput \
                     (install X9VoiD/vmulti-bin for higher-fidelity pen)"
                );
                None
            }
        };

        Ok(Self {
            pen_device: None,
            touch_device,
            vmulti,
        })
    }

    fn pen_device(&mut self) -> EngineResult<HSYNTHETICPOINTERDEVICE> {
        if let Some(d) = self.pen_device {
            return Ok(d);
        }
        let d = unsafe {
            CreateSyntheticPointerDevice(PT_PEN, 1, POINTER_FEEDBACK_DEFAULT)
                .map_err(EngineError::from)?
        };
        self.pen_device = Some(d);
        Ok(d)
    }

    /// Write a VMulti report; on failure open the device again once (it
    /// comes back after a driver restart), else give it up.
    fn write_vmulti(&mut self, report: &super::vmulti::VMultiPenSample) -> EngineResult<()> {
        let Some(v) = self.vmulti.as_mut() else {
            // Gone: the injector moves to the synthetic pen.
            return Err(EngineError::Win32(windows::core::Error::from_thread()));
        };
        let Err(first) = v.write_pen(report) else {
            return Ok(());
        };
        let reopened = VMultiPen::open()
            .ok()
            .and_then(|mut v| v.write_pen(report).is_ok().then_some(v));
        match reopened {
            Some(v) => {
                eprintln!("[inject] VMulti write failed ({first}); reopened the device");
                self.vmulti = Some(v);
                Ok(())
            }
            None => {
                eprintln!(
                    "[inject] VMulti write failed ({first}) and the device can't be reopened"
                );
                self.vmulti = None;
                Err(match first {
                    crate::inject::vmulti::VMultiError::Win32(w)
                    | crate::inject::vmulti::VMultiError::Rejected(w) => EngineError::Win32(w),
                    crate::inject::vmulti::VMultiError::NotFound => {
                        EngineError::Win32(windows::core::Error::from_thread())
                    }
                })
            }
        }
    }
}

impl InputSink for Win32Sink {
    fn apply(&mut self, action: &OsAction) -> EngineResult<()> {
        match action {
            OsAction::Key { vk, down } => send_key(*vk, *down),
            OsAction::MouseMove { x, y } => send_mouse_move_to(*x, *y),
            OsAction::MouseButton { kind, down } => send_mouse_button(*kind, *down),
            OsAction::SyntheticPen(frame) => inject_pen_frame(self.pen_device()?, frame),
            OsAction::SyntheticTouch(frames) => inject_touch_frames(self.touch_device, frames),
            OsAction::VMultiPen(report) => self.write_vmulti(report),
        }
    }

    fn pen_backend(&self) -> Option<PenBackendKind> {
        Some(if self.vmulti.is_some() {
            PenBackendKind::VMulti
        } else {
            PenBackendKind::SyntheticPointer
        })
    }
}

impl Drop for Win32Sink {
    fn drop(&mut self) {
        unsafe {
            DestroySyntheticPointerDevice(self.touch_device);
            if let Some(pen) = self.pen_device {
                DestroySyntheticPointerDevice(pen);
            }
        }
    }
}

fn inject_pen_frame(device: HSYNTHETICPOINTERDEVICE, f: &SyntheticPenFrame) -> EngineResult<()> {
    let (vx, vy) = virtual_screen_origin();
    let pen_info = POINTER_PEN_INFO {
        pointerInfo: POINTER_INFO {
            pointerType: PT_PEN,
            pointerId: 1,
            pointerFlags: f.flags,
            ptPixelLocation: POINT {
                x: f.x - vx,
                y: f.y - vy,
            },
            ..Default::default()
        },
        penFlags: if f.inverted { PEN_FLAG_INVERTED } else { 0 },
        penMask: PEN_MASK_PRESSURE | PEN_MASK_TILT_X | PEN_MASK_TILT_Y,
        pressure: f.pressure,
        rotation: 0,
        tiltX: f.tilt_x,
        tiltY: f.tilt_y,
    };
    let infos = [POINTER_TYPE_INFO {
        r#type: PT_PEN,
        Anonymous: POINTER_TYPE_INFO_0 { penInfo: pen_info },
    }];
    unsafe { InjectSyntheticPointerInput(device, &infos).map_err(EngineError::from) }
}

fn inject_touch_frames(device: HSYNTHETICPOINTERDEVICE, frames: &[TouchFrame]) -> EngineResult<()> {
    if frames.is_empty() {
        return Ok(());
    }
    debug_assert!(frames.len() <= MAX_TOUCH_CONTACTS as usize);
    let infos: Vec<POINTER_TYPE_INFO> = frames
        .iter()
        .map(|f| make_touch_info(f.id, f.x, f.y, f.flags))
        .collect();
    unsafe { InjectSyntheticPointerInput(device, &infos).map_err(EngineError::from) }
}

/// `(SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN)` — the top-left corner of the
/// virtual desktop's bounding rectangle. Equal to (0, 0) only when no
/// monitor extends above or left of the primary; otherwise negative in the
/// extended dimension.
///
/// We need this because of an undocumented coordinate-space mismatch on
/// `InjectSyntheticPointerInput`. The MSDN docs describe `ptPixelLocation`
/// as virtual-desktop pixels (primary-relative, with negatives allowed for
/// monitors that hang above or left of the primary) — same convention as
/// `IDXGIOutput::GetDesc().DesktopCoordinates`. In practice the kernel
/// pointer router treats `ptPixelLocation` as **bbox-relative** (offset
/// from `(SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN)`), so feeding raw DXGI
/// coords lands the synthetic pen exactly `(SM_XVIRTUALSCREEN,
/// SM_YVIRTUALSCREEN)` away from where it should be on any topology with a
/// non-zero virtual-screen origin (issue #16: VDD on the right of a 4K
/// taller than primary → 4K's `top` is negative → pen strokes appear ~3 cm
/// above the physical touch). Subtracting the origin here converts our
/// primary-relative coords to bbox-relative so the kernel routes events
/// onto the right monitor.
///
/// Re-queried per call rather than cached: cheap (~tens of ns), and
/// monitor topology changes (hot-plug, display-arrangement edit) move
/// `SM_*VIRTUALSCREEN` mid-session — caching would freeze the offset at
/// session start.
fn virtual_screen_origin() -> (i32, i32) {
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
        )
    }
}

fn virtual_screen_rect() -> (i32, i32, i32, i32) {
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

/// Build a single touch contact's POINTER_TYPE_INFO. Contact rect is the
/// pixel itself (1×1) — we don't have geometric contact-area data from the
/// Android side, and apps that don't query rcContact are unaffected.
///
/// `(x, y)` arrives in primary-monitor-relative virtual-desktop pixels (DXGI
/// `DesktopCoordinates` space). We translate to virtual-screen-bbox-relative
/// pixels here so the kernel pointer router lands events on the correct
/// monitor — see `virtual_screen_origin` for why.
fn make_touch_info(id: u32, x: i32, y: i32, flags: POINTER_FLAGS) -> POINTER_TYPE_INFO {
    let (vx, vy) = virtual_screen_origin();
    let kx = x - vx;
    let ky = y - vy;
    let touch_info = POINTER_TOUCH_INFO {
        pointerInfo: POINTER_INFO {
            pointerType: PT_TOUCH,
            pointerId: id,
            pointerFlags: flags,
            ptPixelLocation: POINT { x: kx, y: ky },
            ..Default::default()
        },
        touchFlags: 0,
        touchMask: TOUCH_MASK_NONE,
        rcContact: windows::Win32::Foundation::RECT {
            left: kx,
            top: ky,
            right: kx + 1,
            bottom: ky + 1,
        },
        rcContactRaw: windows::Win32::Foundation::RECT {
            left: kx,
            top: ky,
            right: kx + 1,
            bottom: ky + 1,
        },
        orientation: 0,
        pressure: 0,
    };

    POINTER_TYPE_INFO {
        r#type: PT_TOUCH,
        Anonymous: POINTER_TYPE_INFO_0 {
            touchInfo: touch_info,
        },
    }
}

/// One `SendInput` keyboard event. `down=true` is keydown, `false` is keyup.
/// We use `SendInput` rather than the synthetic pointer path because
/// pen-button modifier keys must look like a real keyboard to apps like
/// Krita that only honour modifiers during ongoing pen contact (HANDOFF §2.3
/// #4).
fn send_key(vk: VIRTUAL_KEY, down: bool) -> EngineResult<()> {
    let flags = if down {
        KEYBD_EVENT_FLAGS(0)
    } else {
        KEYEVENTF_KEYUP
    };
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let inputs = [input];
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        return Err(EngineError::Win32(windows::core::Error::from_thread()));
    }
    Ok(())
}

/// One `SendInput` mouse-button event for a `Binding::MouseButton`.
/// HANDOFF §2.3 #4 warned that mouse-button presses get filtered by Windows
/// Ink during in-stroke pen contact — it's still useful for off-stroke
/// barrel-button → right-click style mappings (Wacom Cintiq convention).
fn send_mouse_button(kind: MouseButtonKind, down: bool) -> EngineResult<()> {
    let flags: MOUSE_EVENT_FLAGS = match (kind, down) {
        (MouseButtonKind::Left, true) => MOUSEEVENTF_LEFTDOWN,
        (MouseButtonKind::Left, false) => MOUSEEVENTF_LEFTUP,
        (MouseButtonKind::Right, true) => MOUSEEVENTF_RIGHTDOWN,
        (MouseButtonKind::Right, false) => MOUSEEVENTF_RIGHTUP,
        (MouseButtonKind::Middle, true) => MOUSEEVENTF_MIDDLEDOWN,
        (MouseButtonKind::Middle, false) => MOUSEEVENTF_MIDDLEUP,
    };
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let inputs = [input];
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        return Err(EngineError::Win32(windows::core::Error::from_thread()));
    }
    Ok(())
}

/// Move the legacy mouse cursor to a pen-tip pixel before/while a synthetic
/// mouse button is held. This keeps `SendInput` button events and pen samples
/// in the same screen position for apps that read the mouse cursor instead of
/// the pen pointer coordinates.
fn send_mouse_move_to(x: i32, y: i32) -> EngineResult<()> {
    let (vx, vy, vw, vh) = virtual_screen_rect();
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: normalize_absolute_mouse_coord(x, vx, vw),
                dy: normalize_absolute_mouse_coord(y, vy, vh),
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let inputs = [input];
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        return Err(EngineError::Win32(windows::core::Error::from_thread()));
    }
    Ok(())
}

fn normalize_absolute_mouse_coord(pos: i32, origin: i32, span: i32) -> i32 {
    if span <= 1 {
        return 0;
    }

    let max_index = i64::from(span - 1);
    let rel = (i64::from(pos) - i64::from(origin)).clamp(0, max_index);
    ((rel * 65_535 + max_index / 2) / max_index) as i32
}

#[cfg(test)]
mod tests {
    use super::super::model::pen_pointer_flags;
    use super::super::TouchState;
    use super::*;
    use windows::Win32::UI::Input::Pointer::{
        POINTER_FLAG_DOWN, POINTER_FLAG_FIRSTBUTTON, POINTER_FLAG_INCONTACT, POINTER_FLAG_INRANGE,
        POINTER_FLAG_NEW, POINTER_FLAG_PRIMARY, POINTER_FLAG_UP, POINTER_FLAG_UPDATE,
    };

    #[test]
    fn pen_flags_hover_arrival() {
        // Pen first appears in range, no contact — NEW | INRANGE | UPDATE.
        let f = pen_pointer_flags(false, false, true, false);
        assert!(f & POINTER_FLAG_NEW != POINTER_FLAGS(0));
        assert!(f & POINTER_FLAG_INRANGE != POINTER_FLAGS(0));
        assert!(f & POINTER_FLAG_UPDATE != POINTER_FLAGS(0));
        assert!(f & POINTER_FLAG_INCONTACT == POINTER_FLAGS(0));
    }

    #[test]
    fn pen_flags_contact_arrival_without_hover() {
        // Pen jumps directly from out-of-range to contact (rare but possible
        // when the Android side coalesces the hover frame).
        let f = pen_pointer_flags(false, false, true, true);
        assert!(f & POINTER_FLAG_NEW != POINTER_FLAGS(0));
        assert!(f & POINTER_FLAG_DOWN != POINTER_FLAGS(0));
        assert!(f & POINTER_FLAG_INCONTACT != POINTER_FLAGS(0));
        assert!(f & POINTER_FLAG_FIRSTBUTTON != POINTER_FLAGS(0));
    }

    #[test]
    fn pen_flags_hover_to_contact_emits_down() {
        let f = pen_pointer_flags(true, false, true, true);
        assert!(f & POINTER_FLAG_DOWN != POINTER_FLAGS(0));
        assert!(f & POINTER_FLAG_NEW == POINTER_FLAGS(0));
    }

    #[test]
    fn pen_flags_contact_continuing_emits_update() {
        let f = pen_pointer_flags(true, true, true, true);
        assert!(f & POINTER_FLAG_UPDATE != POINTER_FLAGS(0));
        assert!(f & POINTER_FLAG_DOWN == POINTER_FLAGS(0));
        assert!(f & POINTER_FLAG_INCONTACT != POINTER_FLAGS(0));
    }

    #[test]
    fn pen_flags_contact_to_hover_emits_up_inrange() {
        // Lift-but-still-detected: UP transition while INRANGE persists.
        let f = pen_pointer_flags(true, true, true, false);
        assert!(f & POINTER_FLAG_UP != POINTER_FLAGS(0));
        assert!(f & POINTER_FLAG_INRANGE != POINTER_FLAGS(0));
        assert!(f & POINTER_FLAG_INCONTACT == POINTER_FLAGS(0));
    }

    #[test]
    fn pen_flags_leave_proximity_drops_inrange() {
        let f = pen_pointer_flags(true, false, false, false);
        assert!(f & POINTER_FLAG_UP != POINTER_FLAGS(0));
        assert!(f & POINTER_FLAG_INRANGE == POINTER_FLAGS(0));
    }

    /// PRIMARY must be set on every emitted frame — including the final UP
    /// that takes the pen out of range — so the kernel pointer router
    /// promotes the position to a legacy mouse event and `GetCursorPos`
    /// stays in sync. Without this, Chrome's pen→right-click opens its
    /// context menu at the stale cursor position.
    #[test]
    fn pen_flags_always_primary() {
        let cases = [
            (false, false, true, false), // hover arrival
            (false, false, true, true),  // direct contact
            (true, false, true, true),   // hover → contact
            (true, true, true, true),    // contact continuing
            (true, true, true, false),   // contact → hover
            (true, false, false, false), // leave proximity
            (true, true, false, false),  // contact → out-of-range
        ];
        for (wr, wc, r, c) in cases {
            let f = pen_pointer_flags(wr, wc, r, c);
            assert!(
                f & POINTER_FLAG_PRIMARY != POINTER_FLAGS(0),
                "missing PRIMARY for (was_range={wr}, was_contact={wc}, range={r}, contact={c})"
            );
        }
    }

    #[test]
    fn absolute_mouse_coord_maps_virtual_desktop_edges() {
        assert_eq!(normalize_absolute_mouse_coord(-100, -100, 200), 0);
        assert_eq!(normalize_absolute_mouse_coord(99, -100, 200), 65_535);
        assert_eq!(normalize_absolute_mouse_coord(-101, -100, 200), 0);
        assert_eq!(normalize_absolute_mouse_coord(100, -100, 200), 65_535);
    }

    /// Smoke: build the unified injector. The only failure modes here are
    /// ones we can't fix from inside the test (Service-isolated context, or
    /// a stripped-down WinPE shell with no input subsystem).
    #[test]
    fn create_injector() {
        match InputInjector::new() {
            Ok(_) => {}
            Err(EngineError::Win32(e)) => {
                eprintln!("[skip] InputInjector unavailable in this context: {e:?}");
            }
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }

    /// Inject a single hover sample at (1, 1) and a one-finger touch at
    /// (1, 1). This TAPS THE LIVE DESKTOP, so it only runs when
    /// `PENFLOW_LIVE_INJECT=1` (set inside the test VM, never on a dev box).
    #[test]
    fn pen_and_touch_smoke() {
        if std::env::var("PENFLOW_LIVE_INJECT").as_deref() != Ok("1") {
            eprintln!("[skip] set PENFLOW_LIVE_INJECT=1 to inject into the live desktop");
            return;
        }
        let mut inj = match InputInjector::new() {
            Ok(i) => i,
            Err(EngineError::Win32(e)) => {
                eprintln!("[skip] InputInjector unavailable: {e:?}");
                return;
            }
            Err(other) => panic!("unexpected: {other:?}"),
        };

        let pen = PenSample {
            x: 1,
            y: 1,
            x_logical: 1,
            y_logical: 1,
            pressure: 0.0,
            tilt_x_deg: 0,
            tilt_y_deg: 0,
            in_range: true,
            in_contact: false,
            eraser: false,
            buttons: 0,
            captured_at: None,
        };
        inj.inject_pen(&pen).expect("pen hover");

        let touch_down = vec![TouchPoint {
            id: 1,
            x: 1,
            y: 1,
            state: TouchState::Update,
        }];
        inj.inject_touch(&touch_down).expect("touch down");
        inj.inject_touch(&[]).expect("touch up");
    }
}
