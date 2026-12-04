//! Pen-button binding model (OTD-inspired, design.md §6.6).
//!
//! A `Binding` is "what to do when this pen button changes state". The
//! predecessor hardcoded `Ctrl/Shift/E` in `pen_injector.py`; here that is
//! the **default profile**, and the GUI's bindings replace it per session.
//!
//! Why these specific shapes:
//!   - `KeyTap` for buttons like "press 'E' to toggle eraser" — Krita
//!     consumes a single `keydown/keyup` pair.
//!   - `KeyHold` / `KeyChord` for modifier-style buttons (Ctrl held while
//!     drawing). Predecessor §2.3 #4 explains why we send keyboard events
//!     for modifier buttons rather than mouse clicks: SendInput mouse
//!     clicks get filtered by Windows Ink under concurrent pen contact.
//!   - `EraserToggle` flips the WinRT `Inverted` bit on subsequent pen
//!     samples; design §6.6 calls this out as cleaner than tapping `E`.

use windows::Win32::UI::Input::KeyboardAndMouse::{
    VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_E, VK_END, VK_ESCAPE, VK_HOME,
    VK_INSERT, VK_LEFT, VK_LWIN, VK_MENU, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT,
    VK_SPACE, VK_TAB, VK_UP,
};

/// Which physical mouse button a `Binding::MouseButton` synthesises.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButtonKind {
    Left,
    Right,
    Middle,
}

#[derive(Clone, Debug)]
pub enum Binding {
    /// No-op. Useful as a "disabled" slot in a profile.
    None,
    /// Send `keydown(vk); keyup(vk)` once per button press.
    KeyTap(VIRTUAL_KEY),
    /// Hold one or more keys for the lifetime of the press. On press, each
    /// key is sent down in order; on release, each is sent up in reverse
    /// order (so a `Ctrl+Shift` hold releases Shift before Ctrl, matching
    /// the natural "release inner modifier first" expectation). A
    /// single-key hold is just a one-element `Vec`.
    KeyHold(Vec<VIRTUAL_KEY>),
    /// Send all keys down, then all up, in order. Useful for `Ctrl+Z` style.
    KeyChord(Vec<VIRTUAL_KEY>),
    /// Hold a synthetic mouse button while the barrel is pressed: down on
    /// press, up on release. Used by people who like the Wacom convention
    /// of mapping a barrel button to right-click for the context menu.
    /// HANDOFF §2.3 #4 cautions that mouse-button presses get filtered by
    /// Windows Ink **during ongoing pen contact** — keep this for off-stroke
    /// hover use; for in-stroke modifiers prefer `KeyHold`.
    MouseButton(MouseButtonKind),
    /// Flip the `PEN_FLAG_INVERTED` bit on subsequent pen samples until
    /// pressed again. Krita Windows Ink mode reads the bit as "this is the
    /// eraser end of the pen".
    EraserToggle,
}

/// Bindings for one pen's three buttons + the contact threshold.
///
/// Slot mapping on the MovinkPad Pro 14 (HANDOFF §2.1):
///   - `barrel_1` ↔ `MotionEvent.BUTTON_STYLUS_PRIMARY`
///   - `barrel_2` ↔ `MotionEvent.BUTTON_STYLUS_SECONDARY`
///   - `tertiary` ↔ `MotionEvent.BUTTON_TERTIARY` (the third stylus button —
///     does NOT chord like Wacom Pro Pen 3, despite the docs)
#[derive(Clone, Debug)]
pub struct PenButtonProfile {
    pub barrel_1: Binding,
    pub barrel_2: Binding,
    pub tertiary: Binding,
    /// Pressure must exceed this fraction [0, 1] before we treat the pen as
    /// "in contact" (HANDOFF §1.5 — OTD pattern). Default 0 means any
    /// non-zero pressure registers, matching the predecessor's behaviour.
    pub tip_threshold: f32,
}

impl Default for PenButtonProfile {
    /// Predecessor-compatible default: barrel-1 holds Ctrl, barrel-2 holds
    /// Shift, tertiary taps 'E' (Krita's eraser-toggle shortcut). The
    /// design originally proposed `EraserToggle` (flip the WinRT
    /// `Inverted` bit) as cleaner state, but in practice users find the
    /// behaviour confusing — the pen "becomes" an eraser silently with
    /// no visible UI change in some apps. A 'E' tap goes through Krita's
    /// own tool-switch UI which matches what users expect from the
    /// tertiary button on physical Wacom tablets.
    fn default() -> Self {
        Self {
            barrel_1: Binding::KeyHold(vec![VK_CONTROL]),
            barrel_2: Binding::KeyHold(vec![VK_SHIFT]),
            tertiary: Binding::KeyTap(VK_E),
            tip_threshold: 0.0,
        }
    }
}

impl PenButtonProfile {
    /// Returns a profile that matches the predecessor's exact behaviour
    /// including the `E`-tap for the third button. Provided for users who
    /// want bit-for-bit compatibility while migrating from the old build.
    pub fn predecessor_compat() -> Self {
        Self {
            barrel_1: Binding::KeyHold(vec![VK_CONTROL]),
            barrel_2: Binding::KeyHold(vec![VK_SHIFT]),
            tertiary: Binding::KeyTap(VK_E),
            tip_threshold: 0.0,
        }
    }
}

/// Parse a `+`-separated key combo like "Ctrl+Shift+E" into ordered VKs.
/// Returns `None` if any token fails to resolve. Empty input → `Some(vec![])`
/// — caller should treat that the same as an unrecognised binding.
pub fn key_combo(spec: &str) -> Option<Vec<VIRTUAL_KEY>> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    for tok in trimmed.split('+') {
        let t = tok.trim();
        if t.is_empty() {
            continue;
        }
        out.push(key_from_name(t)?);
    }
    Some(out)
}

/// Map one key name (modifier or single key) to a Win32 `VIRTUAL_KEY`.
/// Case-insensitive on letter / modifier names. Returns `None` for
/// unknown tokens — caller decides the fallback (skip / abort the
/// whole combo / log).
pub fn key_from_name(name: &str) -> Option<VIRTUAL_KEY> {
    let upper = name.to_ascii_uppercase();
    match upper.as_str() {
        // Modifiers, including the JS KeyboardEvent.code aliases the UI
        // can produce ("Meta" → Win key on macOS-style hardware).
        "CTRL" | "CONTROL" => Some(VK_CONTROL),
        "SHIFT" => Some(VK_SHIFT),
        "ALT" | "MENU" | "OPTION" => Some(VK_MENU),
        "WIN" | "META" | "LWIN" | "CMD" | "COMMAND" | "SUPER" => Some(VK_LWIN),
        // Whitespace + edit keys.
        "SPACE" | " " => Some(VK_SPACE),
        "TAB" => Some(VK_TAB),
        "ENTER" | "RETURN" => Some(VK_RETURN),
        "ESC" | "ESCAPE" => Some(VK_ESCAPE),
        "BACKSPACE" | "BACK" => Some(VK_BACK),
        "DEL" | "DELETE" => Some(VK_DELETE),
        "INS" | "INSERT" => Some(VK_INSERT),
        "HOME" => Some(VK_HOME),
        "END" => Some(VK_END),
        "PAGEUP" | "PRIOR" => Some(VK_PRIOR),
        "PAGEDOWN" | "NEXT" => Some(VK_NEXT),
        // Arrow keys, including KeyboardEvent.key style ("ArrowUp").
        "UP" | "ARROWUP" => Some(VK_UP),
        "DOWN" | "ARROWDOWN" => Some(VK_DOWN),
        "LEFT" | "ARROWLEFT" => Some(VK_LEFT),
        "RIGHT" | "ARROWRIGHT" => Some(VK_RIGHT),
        // F1..F24.
        s if s.starts_with('F') && s.len() <= 3 => {
            let n: u16 = s[1..].parse().ok()?;
            if (1..=24).contains(&n) {
                // VK_F1 = 0x70, VK_F2 = 0x71, … VK_F24 = 0x87.
                Some(VIRTUAL_KEY(0x6F + n))
            } else {
                None
            }
        }
        // Single ASCII letter A..Z → VK code = the byte itself.
        s if s.len() == 1 && s.chars().all(|c| c.is_ascii_alphabetic()) => {
            Some(VIRTUAL_KEY(s.as_bytes()[0] as u16))
        }
        // Single digit 0..9 → VK code = the byte itself.
        s if s.len() == 1 && s.chars().all(|c| c.is_ascii_digit()) => {
            Some(VIRTUAL_KEY(s.as_bytes()[0] as u16))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_profile_matches_design_recommendation() {
        let p = PenButtonProfile::default();
        match &p.barrel_1 {
            Binding::KeyHold(keys) => assert_eq!(keys.as_slice(), &[VK_CONTROL]),
            other => panic!("expected KeyHold([VK_CONTROL]), got {other:?}"),
        }
        match &p.barrel_2 {
            Binding::KeyHold(keys) => assert_eq!(keys.as_slice(), &[VK_SHIFT]),
            other => panic!("expected KeyHold([VK_SHIFT]), got {other:?}"),
        }
        assert!(matches!(p.tertiary, Binding::KeyTap(VK_E)));
        assert_eq!(p.tip_threshold, 0.0);
    }

    #[test]
    fn predecessor_compat_uses_e_tap() {
        let p = PenButtonProfile::predecessor_compat();
        assert!(matches!(p.tertiary, Binding::KeyTap(VK_E)));
    }
}
