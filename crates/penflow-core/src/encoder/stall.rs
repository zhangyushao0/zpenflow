//! Watchdog for blocking encoder waits.
//!
//! `IMFMediaEventGenerator::GetEvent` has no timeout. If a hardware encoder
//! wedges (driver hang, GPU reset), the capture thread blocks there forever,
//! and so do `Pipeline::stop` / `Drop` that join it: the session can't end,
//! the GUI can't pause, the virtual display is never removed.
//!
//! Polling instead of blocking would add latency on the time-critical
//! encode thread, so the hot path stays a blocking wait and a watchdog
//! thread watches it: the caller brackets each wait with [`StallWatch::enter`]
//! / [`StallWatch::exit`]; if one wait lasts longer than the limit, the
//! watchdog runs the stall action once (shutting the MFT down, which makes
//! the blocked `GetEvent` return) and [`StallWatch::fired`] reports it.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

struct Inner {
    base: Instant,
    /// Milliseconds since `base` + 1 when a wait started; 0 = not waiting.
    waiting_since: AtomicU64,
    fired: AtomicBool,
    stop: AtomicBool,
}

/// See the module docs.
pub struct StallWatch {
    inner: Arc<Inner>,
    thread: Option<JoinHandle<()>>,
}

impl StallWatch {
    /// Start watching; `on_stall` runs at most once, on the watchdog thread.
    pub fn spawn(limit: Duration, on_stall: impl FnOnce() + Send + 'static) -> Self {
        let inner = Arc::new(Inner {
            base: Instant::now(),
            waiting_since: AtomicU64::new(0),
            fired: AtomicBool::new(false),
            stop: AtomicBool::new(false),
        });
        let w = Arc::clone(&inner);
        let tick = (limit / 4).clamp(Duration::from_millis(5), Duration::from_millis(250));
        let thread = thread::Builder::new()
            .name("penflow-encoder-watchdog".into())
            .spawn(move || {
                let mut on_stall = Some(on_stall);
                while !w.stop.load(Ordering::Acquire) {
                    thread::park_timeout(tick);
                    let since = w.waiting_since.load(Ordering::Acquire);
                    if since == 0 {
                        continue;
                    }
                    let waited = w.base.elapsed().saturating_sub(Duration::from_millis(since - 1));
                    if waited > limit {
                        w.fired.store(true, Ordering::Release);
                        eprintln!("[encoder] no event for {waited:?} (limit {limit:?}); shutting the encoder down");
                        if let Some(f) = on_stall.take() {
                            f();
                        }
                        return;
                    }
                }
            })
            .ok();
        Self { inner, thread }
    }

    /// A blocking wait starts.
    pub fn enter(&self) {
        let now = self.inner.base.elapsed().as_millis() as u64 + 1;
        self.inner.waiting_since.store(now, Ordering::Release);
    }

    /// The blocking wait returned.
    pub fn exit(&self) {
        self.inner.waiting_since.store(0, Ordering::Release);
    }

    /// Whether the stall action ran.
    pub fn fired(&self) -> bool {
        self.inner.fired.load(Ordering::Acquire)
    }
}

impl Drop for StallWatch {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn counter() -> (Arc<AtomicUsize>, impl FnOnce() + Send + 'static) {
        let c = Arc::new(AtomicUsize::new(0));
        let c2 = Arc::clone(&c);
        (c, move || {
            c2.fetch_add(1, Ordering::SeqCst);
        })
    }

    #[test]
    fn fires_once_when_a_wait_exceeds_the_limit() {
        let (calls, action) = counter();
        let w = StallWatch::spawn(Duration::from_millis(50), action);
        w.enter();
        thread::sleep(Duration::from_millis(300));
        assert!(w.fired());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn short_waits_never_fire() {
        let (calls, action) = counter();
        let w = StallWatch::spawn(Duration::from_millis(100), action);
        for _ in 0..15 {
            w.enter();
            thread::sleep(Duration::from_millis(20));
            w.exit();
        }
        thread::sleep(Duration::from_millis(150));
        assert!(!w.fired());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn idle_between_waits_is_not_a_stall() {
        let (calls, action) = counter();
        let w = StallWatch::spawn(Duration::from_millis(50), action);
        thread::sleep(Duration::from_millis(200)); // no wait in progress
        assert!(!w.fired());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn drop_is_prompt() {
        let (_calls, action) = counter();
        let w = StallWatch::spawn(Duration::from_secs(30), action);
        let t = Instant::now();
        drop(w);
        assert!(
            t.elapsed() < Duration::from_millis(200),
            "{:?}",
            t.elapsed()
        );
    }
}
