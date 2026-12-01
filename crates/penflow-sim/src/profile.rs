//! Compact pen-button binding specs for the CLI and scenario files.
//!
//! `SLOT=SPEC` where SLOT is 1, 2 or 3 (barrel 1, barrel 2, tertiary) and
//! SPEC is one of:
//!
//! - `none`
//! - `tap:KEY[+KEY…]`   (one key = tap, several = chord)
//! - `hold:KEY[+KEY…]`
//! - `mouse:left|right|middle`
//! - `eraser`
//!
//! KEY: `ctrl`, `shift`, `alt`, `space`, `tab`, `esc`, `enter`, a letter or
//! a digit. Unspecified slots keep the engine default (hold Ctrl, hold
//! Shift, tap E).

use penflow_core::inject::binding::{Binding, MouseButtonKind, PenButtonProfile};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    VIRTUAL_KEY, VK_CONTROL, VK_ESCAPE, VK_MENU, VK_RETURN, VK_SHIFT, VK_SPACE, VK_TAB,
};

/// Parse one key name.
pub fn parse_key(name: &str) -> Result<VIRTUAL_KEY, String> {
    let n = name.trim().to_ascii_lowercase();
    Ok(match n.as_str() {
        "ctrl" | "control" => VK_CONTROL,
        "shift" => VK_SHIFT,
        "alt" => VK_MENU,
        "space" => VK_SPACE,
        "tab" => VK_TAB,
        "esc" | "escape" => VK_ESCAPE,
        "enter" | "return" => VK_RETURN,
        s if s.len() == 1 && s.as_bytes()[0].is_ascii_alphanumeric() => {
            VIRTUAL_KEY(s.as_bytes()[0].to_ascii_uppercase() as u16)
        }
        _ => return Err(format!("unknown key '{name}'")),
    })
}

/// Inverse of [`parse_key`] for display.
pub fn key_name(vk: VIRTUAL_KEY) -> String {
    match vk {
        VK_CONTROL => "Ctrl".into(),
        VK_SHIFT => "Shift".into(),
        VK_MENU => "Alt".into(),
        VK_SPACE => "Space".into(),
        VK_TAB => "Tab".into(),
        VK_ESCAPE => "Esc".into(),
        VK_RETURN => "Enter".into(),
        VIRTUAL_KEY(c) if (c as u8).is_ascii_alphanumeric() && c < 128 => {
            (c as u8 as char).to_string()
        }
        VIRTUAL_KEY(c) => format!("vk{c:#04x}"),
    }
}

/// Parse one binding SPEC.
pub fn parse_binding(spec: &str) -> Result<Binding, String> {
    let spec = spec.trim();
    let (kind, arg) = spec.split_once(':').unwrap_or((spec, ""));
    let keys = || -> Result<Vec<VIRTUAL_KEY>, String> { arg.split('+').map(parse_key).collect() };
    Ok(match kind.to_ascii_lowercase().as_str() {
        "none" => Binding::None,
        "eraser" => Binding::EraserToggle,
        "hold" => Binding::KeyHold(keys()?),
        "tap" => {
            let k = keys()?;
            if k.len() == 1 {
                Binding::KeyTap(k[0])
            } else {
                Binding::KeyChord(k)
            }
        }
        "mouse" => Binding::MouseButton(match arg.to_ascii_lowercase().as_str() {
            "left" => MouseButtonKind::Left,
            "right" => MouseButtonKind::Right,
            "middle" => MouseButtonKind::Middle,
            other => return Err(format!("unknown mouse button '{other}'")),
        }),
        other => return Err(format!("unknown binding kind '{other}'")),
    })
}

/// Apply `SLOT=SPEC` assignments on top of the default profile.
pub fn parse_profile<'a>(
    assignments: impl IntoIterator<Item = &'a str>,
) -> Result<PenButtonProfile, String> {
    let mut p = PenButtonProfile::default();
    for a in assignments {
        let (slot, spec) = a
            .split_once('=')
            .ok_or_else(|| format!("expected SLOT=SPEC, got '{a}'"))?;
        let b = parse_binding(spec)?;
        match slot.trim() {
            "1" => p.barrel_1 = b,
            "2" => p.barrel_2 = b,
            "3" => p.tertiary = b,
            other => return Err(format!("slot must be 1, 2 or 3, got '{other}'")),
        }
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_kind() {
        let p = parse_profile(["1=mouse:middle", "2=hold:ctrl+shift", "3=tap:ctrl+z"]).unwrap();
        assert!(matches!(
            p.barrel_1,
            Binding::MouseButton(MouseButtonKind::Middle)
        ));
        assert!(matches!(&p.barrel_2, Binding::KeyHold(k) if k == &[VK_CONTROL, VK_SHIFT]));
        assert!(matches!(&p.tertiary, Binding::KeyChord(k) if k.len() == 2));
        assert!(matches!(
            parse_binding("tap:e").unwrap(),
            Binding::KeyTap(VIRTUAL_KEY(0x45))
        ));
        assert!(parse_binding("mouse:x").is_err());
        assert_eq!(key_name(parse_key("space").unwrap()), "Space");
    }
}
