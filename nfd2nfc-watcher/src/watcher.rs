use crate::fsevents::{self, Batch, EventStream, Root, Sink};
use crate::handler;
use log::{debug, error, info};
use nfd2nfc_core::config::{self, ActiveEntry, PathAction};
use nfd2nfc_core::constants::{HEARTBEAT_INTERVAL, HEARTBEAT_PATH, PLIST_PATH};
use nfd2nfc_core::protect::ProtectRules;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tokio::spawn;
use tokio::sync::{Semaphore, mpsc};

/// Maximum number of concurrent file event handler tasks.
const MAX_CONCURRENT_TASKS: usize = 200;

/// Debounce window for deduplicating events on the same path.
const DEBOUNCE_DURATION: Duration = Duration::from_millis(50);

/// Whether an active recursive watch stream other than `entry` already delivers its events.
fn covered_by_recursive_stream(entry: &ActiveEntry, entries: &[ActiveEntry]) -> bool {
    entries.iter().any(|other| {
        other.action == PathAction::Watch
            && other.canonical != entry.canonical
            && entry.canonical.starts_with(&other.canonical)
    })
}

/// Paths to register with FSEvents.
///
/// A watch entry nested inside another recursive watch (e.g. one that re-includes a
/// protected location) gets no root of its own, because the outer one already
/// delivers its events; it still takes part in event filtering.
fn watch_roots(entries: &[ActiveEntry]) -> Vec<Root> {
    entries
        .iter()
        .filter(|e| e.action.is_watch() && !covered_by_recursive_stream(e, entries))
        .map(|e| Root {
            path: e.canonical.clone(),
            recursive: e.action == PathAction::Watch,
        })
        .collect()
}

/// Log a summary of the configured paths. `event` is e.g. "started".
fn log_watch_summary(event: &str, entries: &[ActiveEntry]) {
    let count = |a: PathAction| entries.iter().filter(|e| e.action == a).count();
    if entries.is_empty() {
        info!(
            "nfd2nfc-watcher v{} {}. No paths configured.",
            env!("CARGO_PKG_VERSION"),
            event
        );
    } else {
        info!(
            "nfd2nfc-watcher v{} {}. Paths: {} watch, {} top-level, {} excluded.",
            env!("CARGO_PKG_VERSION"),
            event,
            count(PathAction::Watch),
            count(PathAction::WatchTopLevel),
            count(PathAction::Exclude)
        );
    }
}

/// Spawn a background task that writes to the heartbeat file at a regular interval.
fn spawn_heartbeat_task() {
    let heartbeat_dir = HEARTBEAT_PATH.parent().map(Path::to_path_buf);
    spawn(async move {
        let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
        loop {
            interval.tick().await;
            if let Err(e) = std::fs::write(&*HEARTBEAT_PATH, "")
                && e.kind() == std::io::ErrorKind::NotFound
                && let Some(dir) = &heartbeat_dir
            {
                let _ = std::fs::create_dir_all(dir);
            }
        }
    });
}

/// Spawn a background task that checks if the watcher binary still exists on disk.
/// If removed (e.g. uninstallation), cleans up the plist and heartbeat file, then exits.
fn spawn_binary_watchdog() {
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

/// What the events for one path reported, merged over a debounce window.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Seen {
    pub flags: u32,
}

/// Merge a batch into the pending map. Flags of the same path are OR-ed, so a later
/// event never hides what an earlier one reported.
pub(crate) fn merge_batch(pending: &mut HashMap<PathBuf, Seen>, batch: Batch) {
    for event in batch {
        if event.has(fsevents::DROPPED | fsevents::ROOT_CHANGED) {
            continue;
        }
        pending.entry(event.path).or_default().flags |= event.flags;
    }
}

pub async fn start_watcher(entries: Vec<ActiveEntry>, rules: ProtectRules) {
    let (tx, mut rx) = mpsc::channel(fsevents::CHANNEL_CAPACITY);
    let sink = Sink {
        tx,
        overflow: Arc::new(AtomicBool::new(false)),
    };

    let roots = watch_roots(&entries);
    let _stream = match EventStream::start(&roots, sink.clone()) {
        Ok(stream) => {
            debug!("File system event stream started.");
            stream
        }
        Err(e) => {
            error!(
                "Failed to start file system event stream: {}. Exiting normally (exit code 0).",
                e
            );
            std::process::exit(0);
        }
    };
    log_watch_summary("started", &entries);
    spawn_heartbeat_task();
    spawn_binary_watchdog();

    // Limit the number of concurrently executing tasks using a semaphore.
    let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_TASKS));

    // Process events with debouncing to deduplicate rapid events on the same path.
    let mut pending: HashMap<PathBuf, Seen> = HashMap::new();
    let mut debounce_timer = tokio::time::interval(DEBOUNCE_DURATION);

    loop {
        tokio::select! {
            Some(batch) = rx.recv() => merge_batch(&mut pending, batch),
            _ = debounce_timer.tick() => {
                for (path, _seen) in pending.drain() {
                    let needs = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| !nfd2nfc_core::is_nfc(n));
                    // Path rules and protect patterns. Protected items are skipped silently.
                    if !needs || !config::should_convert(&path, &entries, &rules) {
                        continue;
                    }
                    let sem_clone = semaphore.clone();
                    spawn(async move {
                        let _permit = sem_clone.acquire_owned().await.unwrap();
                        handler::handle_event(path).await;
                    });
                }
            }
        }
    }
}
