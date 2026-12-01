//! Hold back a pen `leave` that is really the start of a stroke.
//!
//! Android sends `ACTION_HOVER_EXIT` immediately before `ACTION_DOWN` when a
//! hovering stylus touches the screen. The released Android client forwards
//! it as `leave` (phase 4), so every stroke reached Windows as "pen left
//! proximity" followed by a brand-new pen arriving with the tip already down.
//! Recorded on a MovinkPad Pro 14: 37 of 37 strokes, with the leave and the
//! down carrying the *same* Android timestamp. Whether this is what makes
//! Krita drop strokes (issue #48) is not established: Krita 5.1.4 in the
//! test VM (software rendering, Windows Ink) drew every stroke of that
//! recording with or without this filter.
//!
//! The fixed client filters this itself, but users who update only the PC
//! side keep the old client, so the server filters too: a `leave` is held for
//! [`LEAVE_GRACE`]; a `down` / `move` arriving within that window (by Android
//! timestamp) cancels it, anything else releases it first, and a timer
//! releases it if nothing arrives. A genuine proximity exit is therefore only
//! delayed by the grace period.

use std::time::{Duration, Instant};

use penflow_protocol::PenEvent;

/// How long a `leave` waits for a touch-down before it is passed on.
pub const LEAVE_GRACE: Duration = Duration::from_millis(50);

const PHASE_DOWN: u8 = 1;
const PHASE_MOVE: u8 = 2;
const PHASE_LEAVE: u8 = 4;

/// See the module docs.
#[derive(Debug, Default)]
pub struct LeaveFilter {
    pending: Option<(PenEvent, Instant)>,
}

impl LeaveFilter {
    /// Create an empty filter.
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one pen event received at `now`; returns the events to inject,
    /// in order.
    pub fn push(&mut self, ev: PenEvent, now: Instant) -> Vec<PenEvent> {
        let mut out = Vec::with_capacity(2);
        if let Some((leave, _)) = self.pending.take() {
            let touches_down = matches!(ev.phase, PHASE_DOWN | PHASE_MOVE);
            let within = ev.ts_ns.saturating_sub(leave.ts_ns) <= LEAVE_GRACE.as_nanos() as i64;
            if !(touches_down && within) {
                out.push(leave);
            }
        }
        if ev.phase == PHASE_LEAVE {
            self.pending = Some((ev, now));
        } else {
            out.push(ev);
        }
        out
    }

    /// When the held `leave` must be released if nothing else arrives.
    pub fn deadline(&self) -> Option<Instant> {
        self.pending.map(|(_, at)| at + LEAVE_GRACE)
    }

    /// Release the held `leave` (deadline passed or the stream ended).
    pub fn flush(&mut self) -> Option<PenEvent> {
        self.pending.take().map(|(ev, _)| ev)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(phase: u8, ts_ms: i64) -> PenEvent {
        PenEvent {
            ts_ns: ts_ms * 1_000_000,
            phase,
            x_norm: 0.5,
            y_norm: 0.5,
            pressure: if matches!(phase, 1 | 2) { 0.5 } else { 0.0 },
            tilt_x: 0.0,
            tilt_y: 0.0,
            buttons: 0,
            tool: 0,
        }
    }

    fn phases(v: &[PenEvent]) -> Vec<u8> {
        v.iter().map(|e| e.phase).collect()
    }

    #[test]
    fn leave_right_before_down_is_dropped() {
        let mut f = LeaveFilter::new();
        let t = Instant::now();
        let mut out = Vec::new();
        for e in [
            ev(0, 0),
            ev(4, 10),
            ev(1, 10),
            ev(2, 18),
            ev(3, 30),
            ev(0, 40),
        ] {
            out.extend(f.push(e, t));
        }
        assert_eq!(phases(&out), vec![0, 1, 2, 3, 0]);
        assert!(f.deadline().is_none());
    }

    #[test]
    fn real_leave_is_released_by_the_next_hover() {
        let mut f = LeaveFilter::new();
        let t = Instant::now();
        let mut out = f.push(ev(0, 0), t);
        out.extend(f.push(ev(4, 10), t));
        assert_eq!(phases(&out), vec![0], "held");
        out.extend(f.push(ev(0, 900), t));
        assert_eq!(phases(&out), vec![0, 4, 0]);
    }

    #[test]
    fn real_leave_is_released_by_the_timer() {
        let mut f = LeaveFilter::new();
        let t = Instant::now();
        assert!(f.push(ev(4, 10), t).is_empty());
        assert_eq!(f.deadline(), Some(t + LEAVE_GRACE));
        assert_eq!(f.flush().map(|e| e.phase), Some(4));
        assert!(f.flush().is_none());
    }

    #[test]
    fn down_long_after_leave_keeps_the_leave() {
        let mut f = LeaveFilter::new();
        let t = Instant::now();
        let mut out = f.push(ev(4, 0), t);
        out.extend(f.push(ev(1, 200), t));
        assert_eq!(phases(&out), vec![4, 1]);
    }

    #[test]
    fn repeated_leaves_keep_only_the_latest_pending() {
        let mut f = LeaveFilter::new();
        let t = Instant::now();
        let mut out = f.push(ev(4, 0), t);
        out.extend(f.push(ev(4, 100), t));
        out.extend(f.push(ev(1, 100), t));
        assert_eq!(phases(&out), vec![4, 1]);
    }
}
