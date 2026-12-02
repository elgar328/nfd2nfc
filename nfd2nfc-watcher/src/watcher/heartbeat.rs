//! The heartbeat file (liveness and applied config for the TUI/CLI) and config file
//! polling.

use super::access;
use log::{info, warn};
use nfd2nfc_core::constants::{CONFIG_PATH, HEARTBEAT_INTERVAL, HEARTBEAT_PATH};
use nfd2nfc_core::file_stamp::FileStamp;
use nfd2nfc_core::utils::{AccessWait, HeartbeatInfo};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::spawn;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

/// Write the heartbeat file without readers ever seeing it empty.
pub(crate) fn write_heartbeat(text: &str) -> std::io::Result<()> {
    let tmp = HEARTBEAT_PATH.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &*HEARTBEAT_PATH)
}

pub(crate) type ConfigStamp = Option<FileStamp>;

/// What tells that the config file changed, without reading it (see `FileStamp`).
/// A permission change counts, so a config that could not be read is read again
/// once it can be.
pub(crate) fn config_stamp() -> ConfigStamp {
    // Follows symlinks, so a linked config is watched through its target.
    FileStamp::of(&CONFIG_PATH)
}

/// Set when the watcher starts stopping: the heartbeat stops at once, so a restart
/// never mistakes the stopping process for the new one.
static STOPPING: AtomicBool = AtomicBool::new(false);

/// The watcher has no working event stream (published in the heartbeat).
static STREAM_DOWN: AtomicBool = AtomicBool::new(false);

// What `set_stream_down` last set on this thread, for tests (`STREAM_DOWN` is shared by
// the tests running in parallel).
#[cfg(test)]
thread_local! {
    pub(super) static SHOWN_DOWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Housekeeping runs of the event loop so far (at least one every
/// `HOUSEKEEPING_INTERVAL`, see `housekeeping`). While the count does not move, the
/// heartbeat stops, so a stuck event loop shows as a stopped watcher (and starting it
/// again replaces the process).
static LOOP_TICKS: AtomicU64 = AtomicU64::new(0);

/// How long the event loop may go without a tick before the heartbeat stops.
const LOOP_STALL: Duration = Duration::from_secs(10);

/// Spawn the heartbeat task: rewrite the heartbeat file (with the applied config hash
/// held in `heartbeat`) at a regular interval while the event loop runs, and notify
/// `config_changed` when the config file looks different from `stamp` (taken before
/// the applied config was read, so no change in between is missed). Ends only once
/// the watcher stops.
pub(super) fn spawn_heartbeat_task(
    heartbeat: Arc<Mutex<String>>,
    config_changed: Arc<Notify>,
    mut stamp: ConfigStamp,
) -> JoinHandle<()> {
    let heartbeat_dir = HEARTBEAT_PATH.parent().map(Path::to_path_buf);
    spawn(async move {
        let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_ticks = LOOP_TICKS.load(Ordering::Relaxed);
        let mut last_move = Instant::now();
        let mut stalled = false;
        let mut write_failing = false;
        loop {
            interval.tick().await;
            // Also while stalled, when nothing below reads it.
            if STOPPING.load(Ordering::Acquire) {
                return;
            }
            let ticks = LOOP_TICKS.load(Ordering::Relaxed);
            // Waiting to open a watch folder (also at startup, before the loop runs) is
            // not a stall: the heartbeat goes on and tells what the wait is for.
            if ticks != last_ticks || access::loop_waiting() {
                last_ticks = ticks;
                last_move = Instant::now();
                if std::mem::take(&mut stalled) {
                    info!("The event loop is running again.");
                }
            } else if !stalled && last_move.elapsed() > LOOP_STALL {
                stalled = true;
                warn!(
                    "The event loop has not run for {}s. The heartbeat stops until it does.",
                    LOOP_STALL.as_secs()
                );
            }
            if !stalled {
                let waiting = access::current_wait();
                // Checked and written under the lock that stopping takes to remove the
                // file, so a write never lands after the removal.
                let hash = heartbeat.lock().unwrap_or_else(|e| e.into_inner());
                if STOPPING.load(Ordering::Acquire) {
                    return;
                }
                let text = heartbeat_text(&hash, waiting, STREAM_DOWN.load(Ordering::Acquire));
                let written = match write_heartbeat(&text) {
                    // The cache folder was removed: make it again and write at once.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => match &heartbeat_dir {
                        Some(dir) => {
                            std::fs::create_dir_all(dir).and_then(|()| write_heartbeat(&text))
                        }
                        None => Err(e),
                    },
                    r => r,
                };
                match written {
                    Ok(()) => {
                        if std::mem::take(&mut write_failing) {
                            info!("The heartbeat file is written again.");
                        }
                    }
                    Err(e) => {
                        if !std::mem::replace(&mut write_failing, true) {
                            warn!(
                                "Cannot write the heartbeat file ({}). The watcher shows as stopped until it can.",
                                e
                            );
                        }
                    }
                }
            }
            let now = config_stamp();
            if now != stamp {
                stamp = now;
                config_changed.notify_one();
            }
        }
    })
}

/// The heartbeat file text for the applied config `hash`.
pub(crate) fn heartbeat_text(hash: &str, waiting: Option<AccessWait>, stream_down: bool) -> String {
    HeartbeatInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        config_hash: hash.to_string(),
        waiting,
        stream_down,
    }
    .to_text()
}

/// Publish whether the watcher has no working event stream (see `state::stream_down`).
pub(super) fn set_stream_down(down: bool) {
    STREAM_DOWN.store(down, Ordering::Release);
    #[cfg(test)]
    SHOWN_DOWN.set(down);
}

/// Count a tick of the event loop (see `LOOP_TICKS`).
pub(super) fn loop_tick() {
    LOOP_TICKS.fetch_add(1, Ordering::Relaxed);
}

/// Stop the heartbeat for good and remove its file, under the lock the heartbeat
/// task writes with, so no write lands after the removal.
pub(super) fn stop_heartbeat(heartbeat: &Mutex<String>) {
    let _heartbeat = heartbeat.lock().unwrap_or_else(|e| e.into_inner());
    STOPPING.store(true, Ordering::Release);
    let _ = std::fs::remove_file(&*HEARTBEAT_PATH);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_text_reads_back() {
        let wait = AccessWait::Folder("/Users/a/Desktop".into());
        let info = HeartbeatInfo::parse(&heartbeat_text("h", Some(wait.clone()), false)).unwrap();
        assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(info.config_hash, "h");
        assert_eq!(info.waiting, Some(wait));
        assert!(!info.stream_down);
        let info = HeartbeatInfo::parse(&heartbeat_text("h", None, true)).unwrap();
        assert_eq!(info.waiting, None);
        assert!(info.stream_down);
    }
}
