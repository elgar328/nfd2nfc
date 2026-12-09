//! The binary watchdog: notices when the watcher's executable is removed
//! (uninstalled: clean up and exit) or replaced (upgraded or rebuilt: restart with the
//! new file, so an old build never keeps running).
//!
//! The executable is checked by the path the process was started with. For a
//! Homebrew install the plist uses the `opt` link, which `brew upgrade` keeps until
//! it points it at the new version (it only removes the `bin` links before
//! installing), so an upgrade shows as a replacement, not a removal.

use super::events::off_workers;
use super::heartbeat::stop_heartbeat;
use super::restarts;
use super::state::end_startup_scan;
use crate::exe::{self, ExeStamp};
use crate::exit_code;
use log::{error, info, warn};
use nfd2nfc_core::constants::{HEARTBEAT_INTERVAL, PLIST_PATH};
use nfd2nfc_core::utils::plist_program_path;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::signal::unix::Signal;
use tokio::spawn;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

/// How long the executable must stay missing before the watcher takes it as
/// removed. A rebuild may delete the file before putting the new one in place, and
/// `brew reinstall` moves the installed version aside while it installs again (the
/// file that comes back counts as a replacement). Waiting costs little, while a
/// wrong cleanup unregisters the service. A reinstall that takes longer (built from
/// source) still ends in a cleanup; the TUI registers the service again when it
/// starts.
const BINARY_GONE_AFTER: Duration = Duration::from_secs(30);

/// How long a different file must stay the same before the watcher restarts with it,
/// so a file still being put in place (Homebrew may relink or re-sign after
/// linking) is not started half-done.
const BINARY_SETTLE: Duration = Duration::from_secs(2);

/// How long a restart waits for a stop request that came in just before it.
/// tokio sees a signal only once its driver has read it, a moment after it arrived.
const SIGTERM_GRACE: Duration = Duration::from_millis(50);

/// Attempts to start the new executable, a second apart.
const EXEC_ATTEMPTS: u32 = 5;

/// Rounds of `EXEC_ATTEMPTS`. A binary that went missing during a round and came back
/// is tried again: in another round, or once more after the last one.
const EXEC_ROUNDS: u32 = 2;

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Keep,
    Removed,
    Replaced,
}

/// What the watchdog has seen of the executable so far.
struct BinaryCheck {
    /// The file at start: the one this process runs.
    start: ExeStamp,
    /// Since when the path has been missing, with no check in between finding it.
    missing_since: Option<Instant>,
    /// A different file at the path, and since when it has stayed the same.
    other: Option<(ExeStamp, Instant)>,
}

impl BinaryCheck {
    fn new(start: ExeStamp) -> BinaryCheck {
        BinaryCheck {
            start,
            missing_since: None,
            other: None,
        }
    }

    /// Judge one look at the path. Timed rather than counted: checks are not evenly
    /// spaced (ticks missed while the runtime was busy are skipped).
    fn check(&mut self, look: std::io::Result<ExeStamp>, now: Instant) -> Verdict {
        match look {
            Ok(stamp) if stamp == self.start => {
                self.missing_since = None;
                self.other = None;
                Verdict::Keep
            }
            Ok(stamp) => {
                self.missing_since = None;
                match self.other {
                    Some((seen, since)) if seen == stamp => {
                        if now.duration_since(since) >= BINARY_SETTLE {
                            Verdict::Replaced
                        } else {
                            Verdict::Keep
                        }
                    }
                    _ => {
                        self.other = Some((stamp, now));
                        Verdict::Keep
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.other = None;
                let since = *self.missing_since.get_or_insert(now);
                if now.duration_since(since) >= BINARY_GONE_AFTER {
                    Verdict::Removed
                } else {
                    Verdict::Keep
                }
            }
            // Any other error (such as a denied permission) says nothing about the
            // file, and a wrong cleanup unregisters the service.
            Err(_) => {
                self.missing_since = None;
                self.other = None;
                Verdict::Keep
            }
        }
    }
}

/// Whether the plist still runs `exe` (the TUI may have pointed it elsewhere since).
fn plist_runs(exe: &Path) -> bool {
    std::fs::read_to_string(&*PLIST_PATH)
        .ok()
        .and_then(|content| plist_program_path(&content))
        .is_some_and(|program| Path::new(&program) == exe)
}

/// Spawn a background task that checks the executable at a regular interval.
/// - Removed (e.g. uninstalled): stops the heartbeat like on SIGTERM (so no write
///   lands after the removal), removes the plist if it still runs this executable,
///   and exits. Not a crash, so the startup scan's crash guard is reset as on a
///   clean stop.
/// - Replaced: notifies `replaced`; the event loop stops cleanly and restarts. The
///   task ends then.
///
/// `None` if the executable could not be identified at start (nothing to watch).
pub(super) fn spawn_binary_watchdog(
    heartbeat: Arc<Mutex<String>>,
    replaced: Arc<Notify>,
) -> Option<JoinHandle<()>> {
    let (Some(path), Some(start)) = (exe::path(), exe::start_stamp()) else {
        return None;
    };
    Some(spawn(async move {
        let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut check = BinaryCheck::new(start);
        loop {
            interval.tick().await;
            let stamp = off_workers(move || ExeStamp::read(path)).await;
            match check.check(stamp, Instant::now()) {
                Verdict::Keep => {}
                Verdict::Removed => {
                    info!("Binary removed. Cleaning up plist and exiting.");
                    stop_heartbeat(&heartbeat);
                    removed(path);
                }
                Verdict::Replaced => {
                    replaced.notify_one();
                    return;
                }
            }
        }
    }))
}

/// The executable is gone (uninstalled): unregister the service if it still runs
/// `path`, and stop for good. Not a crash, so the startup scan's crash guard is reset
/// as on a clean stop. Call after the heartbeat was stopped.
fn removed(path: &Path) -> ! {
    if plist_runs(path) {
        let _ = std::fs::remove_file(&*PLIST_PATH);
    }
    end_startup_scan();
    restarts::clean_stop();
    std::process::exit(exit_code::STOP);
}

/// Whether nothing is at `path` (an error other than not-found says nothing).
fn is_gone(path: &Path) -> bool {
    matches!(path.try_exists(), Ok(false))
}

/// Wait up to `BINARY_GONE_AFTER` for a file to appear at `path` again; returns
/// whether one did.
async fn comes_back(path: &Path) -> bool {
    let deadline = Instant::now() + BINARY_GONE_AFTER;
    while Instant::now() < deadline {
        tokio::time::sleep(HEARTBEAT_INTERVAL).await;
        if !is_gone(path) {
            return true;
        }
    }
    false
}

/// Start the executable at `path` in place of this process, with the same arguments.
/// Returns only on failure.
fn exec_new(path: &Path) -> std::io::Error {
    std::process::Command::new(path)
        .args(std::env::args_os().skip(1))
        .exec()
}

/// Start the new executable in place of this process (same process id, so launchd
/// keeps tracking it). Call after stopping cleanly. A stop requested meanwhile wins.
pub(super) async fn restart(sigterm: Option<&mut Signal>) -> ! {
    // From here on a SIGTERM ends the process at once: one that came after the check
    // below would otherwise reach only this process's handler and be lost by the new
    // one, and `launchctl bootout` would wait for its timeout.
    // SAFETY: restoring a signal's default disposition has no preconditions.
    unsafe { libc::signal(libc::SIGTERM, libc::SIG_DFL) };
    if let Some(sig) = sigterm
        && matches!(
            tokio::time::timeout(SIGTERM_GRACE, sig.recv()).await,
            Ok(Some(()))
        )
    {
        info!("Stopping.");
        std::process::exit(exit_code::STOP);
    }
    let Some(path) = exe::path() else {
        error!("Could not restart with the new binary: its path is unknown. Stopping.");
        std::process::exit(exit_code::STOP);
    };
    for round in 1..=EXEC_ROUNDS {
        for attempt in 1..=EXEC_ATTEMPTS {
            let e = exec_new(path);
            warn!(
                "Could not start the new binary (attempt {} of {}): {}",
                attempt, EXEC_ATTEMPTS, e
            );
            if attempt < EXEC_ATTEMPTS {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
        if !is_gone(path) {
            break;
        }
        // Gone: given the same time to come back as the watchdog gives it (a
        // reinstall moves it aside), then taken as removed.
        if !comes_back(path).await {
            info!("Binary removed. Cleaning up plist and exiting.");
            removed(path);
        }
        if round < EXEC_ROUNDS {
            info!("The new binary is back. Trying again to start it.");
        } else {
            // Back after the last round: one last try before launchd takes over.
            warn!("Could not start the new binary: {}", exec_new(path));
        }
    }
    error!("Could not restart with the new binary. Exiting so launchd starts it again.");
    // Stopping cleared the marker; this end counts towards the restart budget.
    restarts::mark_running();
    std::process::exit(exit_code::RETRY_LATER);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(ino: u64, mtime: i64) -> ExeStamp {
        ExeStamp {
            dev: 1,
            ino,
            len: 100,
            mtime,
            mtime_nsec: 0,
        }
    }

    fn missing() -> std::io::Result<ExeStamp> {
        Err(std::io::ErrorKind::NotFound.into())
    }

    #[tokio::test]
    async fn a_binary_that_comes_back_is_noticed() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("nfd2nfc-watcher");
        assert!(is_gone(&path));
        let put_back = path.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            std::fs::write(&put_back, "new").unwrap();
        });
        let started = Instant::now();
        assert!(comes_back(&path).await);
        assert!(started.elapsed() < BINARY_GONE_AFTER);
        assert!(!is_gone(&path));
    }

    #[test]
    fn removed_only_when_it_stays_missing() {
        let t0 = Instant::now();
        let s = |n| t0 + Duration::from_secs(n);
        let start = stamp(1, 0);
        let mut c = BinaryCheck::new(start);
        assert_eq!(c.check(Ok(start), t0), Verdict::Keep);
        // Missing for a moment (moved away and back), then back.
        assert_eq!(c.check(missing(), s(1)), Verdict::Keep);
        assert_eq!(c.check(missing(), s(20)), Verdict::Keep);
        assert_eq!(c.check(Ok(start), s(21)), Verdict::Keep);
        // Missing at checks close together, then just short of the limit.
        assert_eq!(c.check(missing(), s(40)), Verdict::Keep);
        assert_eq!(c.check(missing(), s(40)), Verdict::Keep);
        assert_eq!(
            c.check(missing(), s(70) - Duration::from_millis(1)),
            Verdict::Keep
        );
        // A stat error says nothing and starts the wait over.
        assert_eq!(
            c.check(Err(std::io::ErrorKind::PermissionDenied.into()), s(71)),
            Verdict::Keep
        );
        assert_eq!(c.check(missing(), s(72)), Verdict::Keep);
        assert_eq!(c.check(missing(), s(101)), Verdict::Keep);
        assert_eq!(c.check(missing(), s(102)), Verdict::Removed);
    }

    #[test]
    fn replaced_once_a_different_file_settles() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let start = stamp(1, 0);
        let mut c = BinaryCheck::new(start);
        // A new file, still changing (rewritten in place: same inode, new mtime).
        assert_eq!(c.check(Ok(stamp(2, 5)), ms(0)), Verdict::Keep);
        assert_eq!(c.check(Ok(stamp(2, 6)), ms(1500)), Verdict::Keep);
        assert_eq!(c.check(Ok(stamp(2, 6)), ms(3000)), Verdict::Keep);
        // The old file came back: nothing to do.
        assert_eq!(c.check(Ok(start), ms(3499)), Verdict::Keep);
        assert_eq!(c.check(Ok(stamp(2, 6)), ms(4000)), Verdict::Keep);
        // A stat error starts the wait over.
        assert_eq!(
            c.check(Err(std::io::ErrorKind::PermissionDenied.into()), ms(5000)),
            Verdict::Keep
        );
        assert_eq!(c.check(Ok(stamp(2, 6)), ms(5500)), Verdict::Keep);
        assert_eq!(c.check(Ok(stamp(2, 6)), ms(7499)), Verdict::Keep);
        assert_eq!(c.check(Ok(stamp(2, 6)), ms(7500)), Verdict::Replaced);
        // The same file rewritten in place also counts.
        let mut c = BinaryCheck::new(start);
        assert_eq!(c.check(Ok(stamp(1, 9)), ms(0)), Verdict::Keep);
        assert_eq!(c.check(Ok(stamp(1, 9)), ms(2000)), Verdict::Replaced);
    }

    #[test]
    fn reinstall_counts_as_replaced() {
        let t0 = Instant::now();
        let s = |n| t0 + Duration::from_secs(n);
        let start = stamp(1, 0);
        let mut c = BinaryCheck::new(start);
        // The installed version is moved aside, then installed again.
        assert_eq!(c.check(missing(), s(0)), Verdict::Keep);
        assert_eq!(c.check(missing(), s(25)), Verdict::Keep);
        assert_eq!(c.check(Ok(stamp(3, 7)), s(26)), Verdict::Keep);
        // Missing again before it settled: the file seen before does not count.
        assert_eq!(c.check(missing(), s(27)), Verdict::Keep);
        assert_eq!(c.check(Ok(stamp(3, 7)), s(28)), Verdict::Keep);
        assert_eq!(c.check(Ok(stamp(3, 7)), s(30)), Verdict::Replaced);
    }
}
