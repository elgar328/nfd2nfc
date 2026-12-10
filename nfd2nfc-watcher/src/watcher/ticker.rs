//! A regular tick for a loop that runs on a blocking thread of its own.
//!
//! The heartbeat and the binary watchdog do a little file work every
//! `HEARTBEAT_INTERVAL`. Each runs its whole loop inside one `spawn_blocking` rather
//! than handing every tick to the blocking pool: tokio ends an idle pool thread after
//! 10 s, but a short task every half second wakes the idle threads in turn (macOS
//! wakes the one that waited longest), so after a burst of conversions dozens of
//! them would stay for good. A thread that is busy with its loop is never woken.

use std::time::{Duration, Instant};

/// Ticks every `period`, like tokio's `interval` with `MissedTickBehavior::Skip`: the
/// first tick comes at once, and ticks missed while the thread was held up are
/// skipped rather than made up for.
pub(super) struct Ticker {
    period: Duration,
    next: Instant,
}

impl Ticker {
    pub(super) fn new(period: Duration) -> Ticker {
        Ticker {
            period,
            next: Instant::now(),
        }
    }

    /// Sleep until the next tick is due.
    pub(super) fn tick(&mut self) {
        let wait = self.next.saturating_duration_since(Instant::now());
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
        self.next = next_deadline(self.next, Instant::now(), self.period);
    }
}

/// The tick after the one due at `next`, seen at `now`: one `period` later, or, when
/// that has passed already, the first one on the same grid after `now`.
fn next_deadline(next: Instant, now: Instant, period: Duration) -> Instant {
    let following = next + period;
    if following > now {
        return following;
    }
    let behind = now.duration_since(following);
    let skipped = behind.as_nanos() / period.as_nanos() + 1;
    following + period * u32::try_from(skipped).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_deadline_skips_missed_ticks() {
        let t0 = Instant::now();
        let ms = |n| Duration::from_millis(n);
        let p = ms(100);
        // On time.
        assert_eq!(next_deadline(t0, t0 + ms(30), p), t0 + ms(100));
        // Exactly at the following tick: the one after it.
        assert_eq!(next_deadline(t0, t0 + ms(100), p), t0 + ms(200));
        // Two and a half periods late: on the grid, after now.
        assert_eq!(next_deadline(t0, t0 + ms(250), p), t0 + ms(300));
    }

    #[test]
    fn a_ticker_ticks_at_once_then_waits() {
        let period = Duration::from_millis(20);
        let started = Instant::now();
        let mut ticker = Ticker::new(period);
        ticker.tick();
        assert!(started.elapsed() < period);
        ticker.tick();
        ticker.tick();
        assert!(started.elapsed() >= 2 * period);
    }
}
