//! Offline replay: push a recorded trace through the production input
//! pipeline (`pen_sample_from_event` → `InputModel`) into a recording sink.

use penflow_core::inject::binding::PenButtonProfile;
use penflow_core::inject::coords::AffineTransform;
use penflow_core::inject::model::{OsAction, PenBackendKind, RecordingSink};
use penflow_core::inject::win_ink::InputInjector;
use penflow_protocol::{
    PenEvent, TouchEvent, CLIENT_PROTOCOL_REAL_LEAVE, MSG_PEN_EVENT, MSG_TOUCH_EVENT,
};
use penflow_server::leave_filter::LeaveFilter;
use penflow_server::session::{pen_sample_from_event, touch_points_from_event};

use crate::trace::Trace;

/// What one inbound frame turned into.
#[derive(Clone, Debug)]
pub struct ReplayStep {
    pub t_us: u64,
    /// Decoded input, for display (`None` for non-input frames).
    pub input: Option<String>,
    pub actions: Vec<OsAction>,
}

/// Result of an offline replay.
#[derive(Clone, Debug)]
pub struct Replay {
    pub steps: Vec<ReplayStep>,
    /// Actions emitted when the session ended (injector teardown).
    pub teardown: Vec<OsAction>,
}

impl Replay {
    /// Every action, in order, including teardown.
    pub fn all_actions(&self) -> Vec<OsAction> {
        self.steps
            .iter()
            .flat_map(|s| s.actions.iter().cloned())
            .chain(self.teardown.iter().cloned())
            .collect()
    }
}

/// Coordinate transform a session would have used for this trace.
pub fn transform_for(trace: &Trace) -> AffineTransform {
    let (x, y, w, h, rot) = trace.header.target;
    AffineTransform::from_normalized_to_rect(x, y, w, h, rot)
}

/// Replay `trace` offline, handling pen leaves the way a live session does
/// for the client that recorded it (a trace without the client's protocol
/// version is taken as protocol 0). `disable_touch` mirrors the session
/// option.
pub fn replay_offline(
    trace: &Trace,
    profile: PenButtonProfile,
    backend: PenBackendKind,
    disable_touch: bool,
) -> Result<Replay, String> {
    let client = trace.header.client_protocol.unwrap_or(0);
    let coords = transform_for(trace);
    let rec = RecordingSink::new();
    let mut inj = InputInjector::with_sink(backend, Box::new(rec.clone()));
    inj.set_pen_profile(profile);
    inj.set_release_bindings_on_leave(client >= CLIENT_PROTOCOL_REAL_LEAVE);
    rec.take();

    let mut steps = Vec::with_capacity(trace.frames.len());
    // Same leave filter as the live session (old clients only), driven by
    // the trace's own receive times instead of a wall clock.
    let mut filter = LeaveFilter::new();
    let filter_leaves = client < CLIENT_PROTOCOL_REAL_LEAVE;
    let t0 = std::time::Instant::now();
    let at = |t_us: u64| t0 + std::time::Duration::from_micros(t_us);
    for f in &trace.frames {
        if let Some(deadline) = filter.deadline() {
            if at(f.t_us) >= deadline {
                if let Some(leave) = filter.flush() {
                    let s = pen_sample_from_event(&leave, &coords, trace.header.vscreen);
                    let _ = inj.inject_pen(&s);
                }
            }
        }
        let input = match f.msg_id {
            MSG_PEN_EVENT => {
                let pe = PenEvent::decode(&f.payload).map_err(|e| format!("t={}: {e}", f.t_us))?;
                let events = if filter_leaves {
                    filter.push(pe, at(f.t_us))
                } else {
                    vec![pe]
                };
                for ev in events {
                    let s = pen_sample_from_event(&ev, &coords, trace.header.vscreen);
                    let _ = inj.inject_pen(&s);
                }
                Some(format!(
                    "pen {} ({:.4},{:.4}) p={:.3} buttons={:03b}{}",
                    phase_name(pe.phase),
                    pe.x_norm,
                    pe.y_norm,
                    pe.pressure,
                    pe.buttons,
                    if pe.is_eraser() { " eraser" } else { "" }
                ))
            }
            MSG_TOUCH_EVENT => {
                let te =
                    TouchEvent::decode(&f.payload).map_err(|e| format!("t={}: {e}", f.t_us))?;
                let snapshot = if disable_touch {
                    Vec::new()
                } else {
                    touch_points_from_event(&te, &coords)
                };
                let _ = inj.inject_touch(&snapshot);
                Some(format!("touch {} contact(s)", te.contacts.len()))
            }
            _ => None,
        };
        steps.push(ReplayStep {
            t_us: f.t_us,
            input,
            actions: rec.take(),
        });
    }
    if let Some(leave) = filter.flush() {
        let s = pen_sample_from_event(&leave, &coords, trace.header.vscreen);
        let _ = inj.inject_pen(&s);
    }
    drop(inj);
    Ok(Replay {
        steps,
        teardown: rec.take(),
    })
}

pub fn phase_name(p: u8) -> &'static str {
    match p {
        PenEvent::HOVER => "hover",
        PenEvent::DOWN => "down",
        PenEvent::MOVE => "move",
        PenEvent::UP => "up",
        PenEvent::LEAVE => "leave",
        _ => "?",
    }
}
