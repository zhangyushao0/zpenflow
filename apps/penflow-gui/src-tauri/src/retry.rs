//! How long the service waits before accepting the next tablet connection.
//!
//! The tablet reconnects on its own within a few seconds of a session
//! ending. When a session fails for a reason that doesn't go away (the
//! encoder can't be created, capture is denied, ...), a fixed short pause
//! turned that into a loop: every 1-3 s a new session enabled the virtual
//! display, failed, and removed it again (screens flashing; without admin
//! rights, a UAC prompt each time), and the error on screen was replaced by
//! "Preparing" before anyone could read it.
//!
//! Consecutive failures now back off exponentially (1 s, 2 s, 4 s, ...
//! capped at 30 s). A clean end, or a session that ran for a while before
//! failing, starts over.

use std::time::Duration;

/// Pause after a session that ended cleanly (tablet left).
pub const AFTER_CLEAN_END: Duration = Duration::from_millis(500);
/// First pause after a failure; doubles per consecutive failure.
pub const FIRST_FAILURE: Duration = Duration::from_secs(1);
/// Longest pause.
pub const MAX_PAUSE: Duration = Duration::from_secs(30);
/// A session that ran at least this long before failing is not part of a
/// failure loop: its failure counts as the first one.
pub const HEALTHY_RUN: Duration = Duration::from_secs(30);

#[derive(Debug, Default)]
pub struct RetryPolicy {
    failures: u32,
}

impl RetryPolicy {
    /// Record how the last session ended (`ran` = how long `Session::run`
    /// lasted) and return the pause before accepting again.
    pub fn after_session(&mut self, failed: bool, ran: Duration) -> Duration {
        if !failed {
            self.failures = 0;
            return AFTER_CLEAN_END;
        }
        if ran >= HEALTHY_RUN {
            self.failures = 0;
        }
        self.failures = self.failures.saturating_add(1);
        let shift = (self.failures - 1).min(16);
        FIRST_FAILURE.saturating_mul(1 << shift).min(MAX_PAUSE)
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.failures
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUICK: Duration = Duration::from_millis(200);

    #[test]
    fn failure_loop_backs_off_to_the_cap() {
        let mut p = RetryPolicy::default();
        let pauses: Vec<u64> = (0..8)
            .map(|_| p.after_session(true, QUICK).as_secs())
            .collect();
        assert_eq!(pauses, vec![1, 2, 4, 8, 16, 30, 30, 30]);
        assert_eq!(p.consecutive_failures(), 8);
    }

    #[test]
    fn clean_end_resets() {
        let mut p = RetryPolicy::default();
        p.after_session(true, QUICK);
        p.after_session(true, QUICK);
        assert_eq!(p.after_session(false, QUICK), AFTER_CLEAN_END);
        assert_eq!(p.after_session(true, QUICK), FIRST_FAILURE);
    }

    #[test]
    fn failure_after_a_long_session_starts_over() {
        let mut p = RetryPolicy::default();
        for _ in 0..5 {
            p.after_session(true, QUICK);
        }
        assert_eq!(p.after_session(true, HEALTHY_RUN), FIRST_FAILURE);
        assert_eq!(p.after_session(true, QUICK), Duration::from_secs(2));
    }

    #[test]
    fn many_failures_do_not_overflow() {
        let mut p = RetryPolicy::default();
        for _ in 0..10_000 {
            assert!(p.after_session(true, QUICK) <= MAX_PAUSE);
        }
    }
}
