//! Penflow test harness.
//!
//! - [`tablet::FakeTablet`]: a scripted Android client speaking the wire
//!   protocol over loopback TCP.
//! - [`script`]: JSON scenario files (pen strokes, buttons, touch, waits,
//!   disconnects) the fake tablet plays.
//! - [`trace`] + [`replay`]: load an input trace recorded by a real session
//!   (`PENFLOW_INPUT_TRACE`) and push it through the exact production input
//!   pipeline, offline with a recording sink or live against a session.
//! - [`profile`]: compact pen-button binding specs (`1=hold:ctrl`).
//! - [`headless`]: run a real `Session` on loopback TCP with an injector
//!   chosen by the caller (recording for tests, live inside the test VM).
//!
//! Nothing here touches the live desktop unless a caller explicitly asks
//! for the live injector.

pub mod headless;
pub mod profile;
pub mod replay;
pub mod script;
pub mod tablet;
pub mod trace;

/// Human-readable one-liner for an OS action.
pub fn describe(a: &penflow_core::inject::model::OsAction) -> String {
    use penflow_core::inject::model::OsAction;
    match a {
        OsAction::Key { vk, down } => format!(
            "key {} {}",
            profile::key_name(*vk),
            if *down { "down" } else { "up" }
        ),
        OsAction::MouseMove { x, y } => format!("mouse move ({x},{y})"),
        OsAction::MouseButton { kind, down } => {
            format!("mouse {kind:?} {}", if *down { "down" } else { "up" })
        }
        OsAction::SyntheticPen(f) => format!(
            "pen ({},{}) p={} flags={:#07x}{}",
            f.x,
            f.y,
            f.pressure,
            f.flags.0,
            if f.inverted { " inverted" } else { "" }
        ),
        OsAction::VMultiPen(r) => format!(
            "vmulti ({},{}) p={} {}{}{}",
            r.x,
            r.y,
            r.pressure,
            if r.in_range { "range" } else { "out" },
            if r.tip_down { "+tip" } else { "" },
            if r.inverted { "+invert" } else { "" },
        ),
        OsAction::SyntheticTouch(frames) => {
            let parts: Vec<String> = frames
                .iter()
                .map(|t| format!("#{}({},{}) {:#07x}", t.id, t.x, t.y, t.flags.0))
                .collect();
            format!("touch [{}]", parts.join(", "))
        }
    }
}

/// Keys / mouse buttons left down after applying `actions` in order.
pub fn still_held(actions: &[penflow_core::inject::model::OsAction]) -> Vec<String> {
    use penflow_core::inject::model::OsAction;
    let mut held: Vec<String> = Vec::new();
    for a in actions {
        let (name, down) = match a {
            OsAction::Key { vk, down } => (format!("key {}", profile::key_name(*vk)), *down),
            OsAction::MouseButton { kind, down } => (format!("mouse {kind:?}"), *down),
            _ => continue,
        };
        held.retain(|h| h != &name);
        if down {
            held.push(name);
        }
    }
    held
}
