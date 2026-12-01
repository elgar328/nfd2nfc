//! The heartbeat file (liveness and applied config for the TUI/CLI), config file
//! polling, and the watchdog that cleans up when the binary is removed.

use log::{info, warn};
use nfd2nfc_core::constants::{CONFIG_PATH, HEARTBEAT_INTERVAL, HEARTBEAT_PATH, PLIST_PATH};
use nfd2nfc_core::utils::HeartbeatInfo;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::spawn;
use tokio::sync::Notify;

/// Write the heartbeat file without readers ever seeing it empty.
pub(crate) fn write_heartbeat(text: &str) -> std::io::Result<()> {
    let tmp = HEARTBEAT_PATH.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &*HEARTBEAT_PATH)
}

pub(crate) type ConfigStamp = Option<(std::time::SystemTime, u64, u64)>;

/// File identity used to notice config changes cheaply: (mtime, length, inode).
pub(crate) fn config_stamp() -> ConfigStamp {
    // Follows symlinks, so a linked config is watched through its target.
    let meta = std::fs::metadata(&*CONFIG_PATH).ok()?;
    Some((meta.modified().ok()?, meta.len(), meta.ino()))
}

/// Set when the watcher starts stopping: the heartbeat stops at once, so a restart
/// never mistakes the stopping process for the new one.
static STOPPING: AtomicBool = AtomicBool::new(false);

/// Debounce ticks of the event loop so far. The heartbeat stops while it does not
/// move, so a stuck event loop shows as a stopped watcher (and starting it again
/// replaces the process).
static LOOP_TICKS: AtomicU64 = AtomicU64::new(0);

/// How long the event loop may go without a tick before the heartbeat stops.
const LOOP_STALL: Duration = Duration::from_secs(10);

/// Spawn the heartbeat task: rewrite the heartbeat file at a regular interval while
/// the event loop runs, and notify `config_changed` when the config file looks
/// different from `stamp` (taken before the applied config was read, so no change
/// in between is missed).
pub(super) fn spawn_heartbeat_task(
    heartbeat: Arc<Mutex<String>>,
    config_changed: Arc<Notify>,
    mut stamp: ConfigStamp,
) {
    let heartbeat_dir = HEARTBEAT_PATH.parent().map(Path::to_path_buf);
    spawn(async move {
        let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
        let mut last_ticks = LOOP_TICKS.load(Ordering::Relaxed);
        let mut last_move = Instant::now();
        let mut stalled = false;
        loop {
            interval.tick().await;
            let ticks = LOOP_TICKS.load(Ordering::Relaxed);
            if ticks != last_ticks {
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
                // Checked and written under the lock that stopping takes to remove the
                // file, so a write never lands after the removal.
                let text = heartbeat.lock().unwrap_or_else(|e| e.into_inner());
                if STOPPING.load(Ordering::Acquire) {
                    return;
                }
                if let Err(e) = write_heartbeat(&text)
                    && e.kind() == std::io::ErrorKind::NotFound
                    && let Some(dir) = &heartbeat_dir
                {
                    let _ = std::fs::create_dir_all(dir);
                }
            }
            let now = config_stamp();
            if now != stamp {
                stamp = now;
                config_changed.notify_one();
            }
        }
    });
}

/// Spawn a background task that checks if the watcher binary still exists on disk.
/// If removed (e.g. uninstallation), cleans up the plist and heartbeat file, then exits.
pub(super) fn spawn_binary_watchdog() {
    let exe_path = match std::env::current_exe().ok() {
        Some(p) => p,
        None => return,
    };
    spawn(async move {
        let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
        loop {
            interval.tick().await;
            if !exe_path.exists() {
                info!("Binary removed. Cleaning up plist and exiting.");
                let _ = std::fs::remove_file(&*PLIST_PATH);
                let _ = std::fs::remove_file(&*HEARTBEAT_PATH);
                std::process::exit(0);
            }
        }
    });
}

pub(crate) fn heartbeat_text(hash: &str) -> String {
    HeartbeatInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        config_hash: hash.to_string(),
    }
    .to_text()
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
