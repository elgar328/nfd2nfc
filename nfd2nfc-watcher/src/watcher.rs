use crate::handler;
use log::{debug, error, info};
use nfd2nfc_core::config::{self, ActiveEntry, PathAction};
use nfd2nfc_core::constants::{HEARTBEAT_INTERVAL, HEARTBEAT_PATH, PLIST_PATH};
use nfd2nfc_core::normalizer::NormalizationTarget;
use nfd2nfc_core::protect::ProtectRules;
use notify::{Error as NotifyError, Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::spawn;
use tokio::sync::Semaphore;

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

/// Register watch paths with the notify watcher. Returns (watch_count, top_level_count, exclude_count).
///
/// A watch entry nested inside another recursive watch (e.g. one that re-includes a
/// protected location) gets no stream of its own, because the outer stream already
/// delivers its events; it still takes part in event filtering.
fn register_watch_paths(
    watcher: &mut RecommendedWatcher,
    entries: &[ActiveEntry],
) -> (usize, usize, usize) {
    let mut watch_count = 0usize;
    let mut top_level_count = 0usize;
    let mut exclude_count = 0usize;

    for entry in entries {
        let notify_mode = match entry.action {
            PathAction::Watch => RecursiveMode::Recursive,
            PathAction::WatchTopLevel => RecursiveMode::NonRecursive,
            PathAction::Exclude => {
                exclude_count += 1;
                continue;
            }
        };
        let counter = match entry.action {
            PathAction::Watch => &mut watch_count,
            _ => &mut top_level_count,
        };
        if covered_by_recursive_stream(entry, entries) {
            debug!(
                "Path covered by an outer watch stream: {}",
                entry.canonical.display()
            );
            *counter += 1;
            continue;
        }
        match watcher.watch(&entry.canonical, notify_mode) {
            Ok(()) => {
                debug!("Watching path: {}", entry.canonical.display());
                *counter += 1;
            }
            Err(e) => error!(
                "Failed to watch path: {} - {}",
                entry.canonical.display(),
                e
            ),
        }
    }

    (watch_count, top_level_count, exclude_count)
}

/// Log a summary of the registered watch paths.
fn log_watch_summary(watch_count: usize, top_level_count: usize, exclude_count: usize) {
    if watch_count == 0 && top_level_count == 0 && exclude_count == 0 {
        info!(
            "nfd2nfc-watcher v{} started. No paths configured.",
            env!("CARGO_PKG_VERSION")
        );
    } else {
        info!(
            "nfd2nfc-watcher v{} started. Paths: {} watch, {} top-level, {} excluded.",
            env!("CARGO_PKG_VERSION"),
            watch_count,
            top_level_count,
            exclude_count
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

pub async fn start_watcher(
    rt_handle: tokio::runtime::Handle,
    entries: Vec<ActiveEntry>,
    rules: ProtectRules,
) {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1024);

    let mut watcher = match RecommendedWatcher::new(
        move |res: Result<Event, NotifyError>| {
            let tx = tx.clone();
            let rt_handle = rt_handle.clone();
            rt_handle.spawn(async move {
                if let Err(e) = tx.send(res).await {
                    error!("Failed to send file event: {}", e);
                }
            });
        },
        notify::Config::default(),
    ) {
        Ok(w) => {
            debug!("File system event watcher initialized.");
            w
        }
        Err(e) => {
            error!(
                "Failed to initialize file system event watcher: {}. Exiting normally (exit code 0).",
                e
            );
            std::process::exit(0);
        }
    };

    let (watch_count, top_level_count, exclude_count) =
        register_watch_paths(&mut watcher, &entries);
    log_watch_summary(watch_count, top_level_count, exclude_count);
    spawn_heartbeat_task();
    spawn_binary_watchdog();

    // Limit the number of concurrently executing tasks using a semaphore.
    let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_TASKS));

    // Process events with debouncing to deduplicate rapid events on the same path.
    let mut pending: HashMap<PathBuf, Event> = HashMap::new();
    let mut debounce_timer = tokio::time::interval(DEBOUNCE_DURATION);

    loop {
        tokio::select! {
            Some(res) = rx.recv() => {
                match res {
                    Ok(event) => {
                        let event_path = match event.paths.first() {
                            Some(path) => path,
                            None => continue,
                        };

                        let file_name = match event_path.file_name().and_then(|s| s.to_str()) {
                            Some(name) => name,
                            None => continue,
                        };
                        // Early filter: skip files already in NFC (cheap, rejects most events)
                        if !NormalizationTarget::NFC.needs_conversion(file_name) {
                            continue;
                        }

                        // Path rules and protect patterns. Protected items are skipped silently.
                        if !config::should_convert(event_path, &entries, &rules) {
                            continue;
                        }

                        // Same path overwrites previous event (deduplication).
                        pending.insert(event_path.clone(), event);
                    }
                    Err(e) => error!("FS watcher error: {}", e),
                }
            }
            _ = debounce_timer.tick() => {
                for (_path, event) in pending.drain() {
                    let sem_clone = semaphore.clone();
                    spawn(async move {
                        let _permit = sem_clone.acquire_owned().await.unwrap();
                        handler::handle_event(event).await;
                    });
                }
            }
        }
    }
}
