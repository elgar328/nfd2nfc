//! Restart budget. launchd starts the watcher again after a crash or an exit with an
//! error; a watcher that keeps failing right away would be started over and over.
//! A run that ends without a clean stop leaves its `running` marker behind; the next
//! start records it, and after `MAX_UNCLEAN` of them within `WINDOW` the watcher stops
//! for good (exit 0) until the service is loaded again (`load_service` in nfd2nfc
//! clears the record).

use crate::exit_code;
use crate::resume::unix_now;
use log::error;
use nfd2nfc_core::constants::{HEARTBEAT_PATH, RUNNING_MARKER_PATH, UNCLEAN_EXITS_PATH};
use std::time::Duration;

/// Unclean ends within `WINDOW` that stop the watcher.
const MAX_UNCLEAN: usize = 3;
const WINDOW: Duration = Duration::from_secs(10 * 60);
/// Recorded times kept.
const KEEP: usize = 10;
/// A run that lasted this long is taken as stable: older failures are forgotten.
pub(super) const STABLE_AFTER: Duration = Duration::from_secs(5 * 60);

/// Whether `times` (unix seconds) hold too many unclean ends before `now`.
fn too_many(times: &[u64], now: u64) -> bool {
    times
        .iter()
        .filter(|t| now.saturating_sub(**t) <= WINDOW.as_secs())
        .count()
        >= MAX_UNCLEAN
}

fn read_times() -> Vec<u64> {
    std::fs::read_to_string(&*UNCLEAN_EXITS_PATH)
        .map(|text| text.lines().filter_map(|l| l.trim().parse().ok()).collect())
        .unwrap_or_default()
}

fn write_times(times: &[u64]) {
    let start = times.len().saturating_sub(KEEP);
    let text: String = times[start..].iter().map(|t| format!("{t}\n")).collect();
    let _ = std::fs::write(&*UNCLEAN_EXITS_PATH, text);
}

/// Call at start, once the cache folder exists. Records an unclean end of the last
/// run, stops for good if there were too many lately, and marks this run as running.
pub(crate) fn check_at_start() {
    if std::fs::remove_file(&*RUNNING_MARKER_PATH).is_ok() {
        let mut times = read_times();
        let now = unix_now();
        times.push(now);
        write_times(&times);
        if too_many(&times, now) {
            error!(
                "The watcher stopped after {} failures within {} minutes. Run \
                 `nfd2nfc watcher restart` to start it again.",
                MAX_UNCLEAN,
                WINDOW.as_secs() / 60
            );
            let _ = std::fs::remove_file(&*HEARTBEAT_PATH);
            std::process::exit(exit_code::STOP);
        }
    }
    mark_running();
}

/// Mark this run as running: unless `clean_stop` is called, the next start counts
/// it as a failure.
pub(crate) fn mark_running() {
    let _ = std::fs::write(&*RUNNING_MARKER_PATH, "");
}

/// This run ends on purpose (a stop, a restart on a new binary, a removed binary).
pub(crate) fn clean_stop() {
    let _ = std::fs::remove_file(&*RUNNING_MARKER_PATH);
}

/// This run has lasted `STABLE_AFTER`: forget earlier failures.
pub(super) fn stable() {
    let _ = std::fs::remove_file(&*UNCLEAN_EXITS_PATH);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stops_after_three_failures_within_ten_minutes() {
        let now = 1_000_000;
        assert!(!too_many(&[], now));
        assert!(!too_many(&[now - 60, now], now));
        assert!(too_many(&[now - 600, now - 60, now], now));
        // One of them is older than the window.
        assert!(!too_many(&[now - 601, now - 60, now], now));
        assert!(too_many(&[now - 5000, now - 300, now - 200, now], now));
        // A clock that went backwards counts as recent.
        assert!(too_many(&[now + 50, now - 1, now], now));
    }
}
