//! The watcher's event loop. Its parts live in the submodules: `heartbeat` (heartbeat
//! file, config polling), `access` (opening watch folders, which may wait for macOS
//! to grant access), `binary` (removed or replaced executable), `events`
//! (merging and handling events), `checks` (disk checks before a scan, one task per
//! volume), `state` (applying configs, the event stream,
//! replay and startup scan) and `stop` (stopping cleanly, saving the resume point).

mod access;
mod binary;
mod checks;
mod events;
mod heartbeat;
pub(crate) mod restarts;
mod state;
mod stop;
mod ticker;

pub(crate) use heartbeat::{config_stamp, heartbeat_text, write_heartbeat};
pub(crate) use state::load_config_file;

use crate::fsevents::{self, EventStream, Sink};
use crate::resume;
use crate::scanner::{Kind, ScanQueue, rescan_jobs};
use binary::spawn_binary_watchdog;
use checks::FolderChecks;
use events::{
    Backlog, Handling, Pending, handle_pending, mark_dirty, merge_batch, request_rescans,
    spawn_counted,
};
use heartbeat::{ConfigStamp, loop_tick, spawn_heartbeat_task, stop_heartbeat};
use log::{debug, error, info, warn};
use nfd2nfc_core::config::ActiveEntry;
use nfd2nfc_core::constants::{CONFIG_PATH, HEARTBEAT_INTERVAL};
use nfd2nfc_core::scan::{RulesCell, ScanRules, rules_fingerprint, with_inodes};
use state::{
    Active, Apply, Background, Loaded, Replay, abort_replay, check_ids_wrapped, check_replay,
    handle_background, log_watch_summary, retry_stream, start_full_scan, stream_down, watch_roots,
};
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use stop::shut_down;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::{Notify, Semaphore, mpsc};
use tokio::task::{JoinError, JoinHandle};
use tokio::time::MissedTickBehavior;

/// Conversions running at once. Each keeps one blocking thread busy while it runs, so
/// this bounds the blocking threads conversions keep busy. The blocking pool itself is
/// not capped: the heartbeat and binary watchdog each hold a thread of it for good, and
/// config reads and revalidation use it too and must never wait behind conversions.
/// Local volumes convert as fast with a few; more keep a slow (network) volume busy.
const MAX_CONCURRENT_TASKS: usize = 64;

/// Debounce window for deduplicating events on the same path.
const DEBOUNCE_DURATION: Duration = Duration::from_millis(50);

/// Clears the flag when dropped, also when the task panics.
struct ClearOnDrop(Arc<AtomicBool>);

impl Drop for ClearOnDrop {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// How often regular work runs while no events come in (see `housekeeping`).
const HOUSEKEEPING_INTERVAL: Duration = HEARTBEAT_INTERVAL;

/// How often the applied entries are checked against the disk (renamed or removed
/// folders, a watch path that appeared).
const REVALIDATE_INTERVAL: Duration = Duration::from_secs(5);

/// The background tasks the watcher cannot do without.
struct Tasks {
    heartbeat: Option<JoinHandle<()>>,
    watchdog: Option<JoinHandle<()>>,
}

impl Tasks {
    /// Resolves once one of them panicked, with its name. One that ends normally (the
    /// watchdog after noticing a replaced binary) is no longer watched.
    async fn failure(&mut self) -> (&'static str, JoinError) {
        let Tasks {
            heartbeat,
            watchdog,
        } = self;
        loop {
            let (name, result) = tokio::select! {
                r = async { heartbeat.as_mut().unwrap().await }, if heartbeat.is_some() => {
                    *heartbeat = None;
                    ("heartbeat", r)
                }
                r = async { watchdog.as_mut().unwrap().await }, if watchdog.is_some() => {
                    *watchdog = None;
                    ("binary watchdog", r)
                }
                else => std::future::pending().await,
            };
            if let Err(e) = result {
                return (name, e);
            }
        }
    }
}

/// Wait for blocking setup work, but stop at once on SIGTERM (nothing to save yet: the
/// startup scan has not started), or when a background task failed. `None` if the
/// work panicked.
async fn or_stop<T>(
    sigterm: &mut Option<Signal>,
    heartbeat: &Mutex<String>,
    tasks: &mut Tasks,
    task: JoinHandle<T>,
) -> Option<T> {
    let result = tokio::select! {
        result = task => result,
        _ = async { sigterm.as_mut().unwrap().recv().await }, if sigterm.is_some() => {
            info!("Stopping...");
            stop_heartbeat(heartbeat);
            restarts::clean_stop();
            std::process::exit(crate::exit_code::STOP);
        }
        (name, e) = tasks.failure() => task_failed(name, e, heartbeat),
    };
    result.ok()
}

/// Regular work that does not wait for events: count a loop tick (the heartbeat stops
/// when they stop), rescan after events were dropped or event ids wrapped, and check
/// the history replay.
/// Runs on every debounce tick and at least every `HOUSEKEEPING_INTERVAL`.
fn housekeeping(active: &mut Active, queue: &ScanQueue, sink: &Sink) {
    loop_tick();
    if sink.overflow.swap(false, Ordering::AcqRel) {
        warn!("Too many file system events at once; rescanning watch paths...");
        mark_dirty(&active.dirty, "file system events were dropped");
        abort_replay(active, queue, sink, "too many events at once", true);
        let (_, rules) = queue.rules().snapshot();
        for job in rescan_jobs(None, &rules) {
            queue.request(job, Kind::Rescan);
        }
    }
    check_replay(active, queue, sink);
    check_ids_wrapped(active, queue);
}

/// Read the config file again off the event loop; the result comes back as
/// `Background::Reloaded`.
fn spawn_reload(active: &mut Active, h: &Handling, tx: &mpsc::Sender<Background>) {
    let tx = tx.clone();
    let epoch = active.epoch;
    // Numbered, so a slow read never lands after a newer one.
    let read = active.next_read();
    let known = active.roots.clone();
    spawn_counted(h, move || {
        let loaded = load_config_file(&CONFIG_PATH);
        let entries = loaded.config.active_entries();
        // New watch folders are opened here, off the loop (see `access`).
        if loaded.error.is_none() {
            access::probe(&watch_roots(&entries), &known, false);
        }
        let inodes = with_inodes(&entries);
        let _ = tx.blocking_send(Background::Reloaded {
            loaded,
            inodes,
            epoch,
            read,
        });
    });
}

/// Check the applied config's paths on disk again, off the event loop; the result
/// comes back as `Background::Revalidated`. One at a time: returns false (nothing
/// started) while one runs.
fn spawn_revalidation(
    active: &Active,
    h: &Handling,
    tx: &mpsc::Sender<Background>,
    revalidating: &Arc<AtomicBool>,
) -> bool {
    if revalidating.swap(true, Ordering::AcqRel) {
        return false;
    }
    let tx = tx.clone();
    let epoch = active.epoch;
    let mut config = active.config.clone();
    let busy = ClearOnDrop(revalidating.clone());
    let known = active.roots.clone();
    spawn_counted(h, move || {
        config.refresh_statuses();
        let entries = config.active_entries();
        // A watch folder that appeared is opened here, off the loop.
        access::probe(&watch_roots(&entries), &known, false);
        let inodes = with_inodes(&entries);
        // Cleared before the result is sent, so the next one can start as soon as
        // this result is seen.
        drop(busy);
        let _ = tx.blocking_send(Background::Revalidated {
            config,
            inodes,
            epoch,
        });
    });
    true
}

/// A task the watcher cannot do without (heartbeat, binary watchdog) panicked.
fn task_failed(task: &str, e: JoinError, heartbeat: &Mutex<String>) -> ! {
    exit_fatal(&format!("The {task} task failed ({e})"), heartbeat)
}

/// Something the watcher cannot run without failed: exit with an error so the
/// service is started again (this counts toward the restart budget).
fn exit_fatal(what: &str, heartbeat: &Mutex<String>) -> ! {
    error!("{what}; exiting so launchd starts it again...");
    stop_heartbeat(heartbeat);
    resume::discard();
    std::process::exit(crate::exit_code::FATAL);
}

/// The entries with the inodes of their folders (see `with_inodes`), and the devices
/// of the watch folders for the resume check (`u64::MAX` when unreadable).
fn entry_folders(entries: &[ActiveEntry]) -> (Vec<(ActiveEntry, u64)>, Vec<u64>) {
    let devs = entries
        .iter()
        .filter(|e| e.action.is_watch())
        .map(|e| {
            std::fs::metadata(&e.canonical)
                .map(|m| m.dev())
                .unwrap_or(u64::MAX)
        })
        .collect();
    (with_inodes(entries), devs)
}

/// Open the watch folders, decide between a history replay and a full startup scan,
/// and start the event stream. A stop requested meanwhile ends the process (see
/// `or_stop`).
async fn setup(
    loaded: Loaded,
    sigterm: &mut Option<Signal>,
    tasks: &mut Tasks,
    sink: &Sink,
    heartbeat: &Mutex<String>,
) -> (Active, ScanQueue) {
    let config = loaded.config;
    let entries = config.active_entries();
    let roots = watch_roots(&entries);

    // Before the resume state is taken: a stop while waiting leaves it for the next
    // start. The entry folders are looked up in the same task after the wait, so a
    // stalled volume does not hold up a stop either.
    let (probe_roots, probe_entries) = (roots.clone(), entries.clone());
    let looked_up = or_stop(
        sigterm,
        heartbeat,
        tasks,
        tokio::task::spawn_blocking(move || {
            access::probe(&probe_roots, &[], true);
            entry_folders(&probe_entries)
        }),
    )
    .await;
    // Only if that task panicked: no devices means no resume (a full scan), and inode
    // 0 makes the first revalidation rescan the watch folders once.
    let (root_inodes, entry_devs) =
        looked_up.unwrap_or_else(|| (entries.iter().map(|e| (e.clone(), 0)).collect(), Vec::new()));
    let protect = config.watch_protect_rules();

    // Resume from the last run's change history when nothing is uncertain.
    let saved = resume::take();
    let fingerprint = rules_fingerprint(&root_inodes, &protect);
    let now = resume::Now {
        version: resume::build_id(),
        config_hash: &loaded.hash,
        fingerprint: &fingerprint,
        unix_time: resume::unix_now(),
        current_event_id: fsevents::current_event_id(),
        data_volume: resume::data_volume(),
        entry_devs,
    };
    let since = match resume::plan_resume(saved.as_ref(), &now) {
        Ok(id) => Some(id),
        Err(reason) => {
            debug!("Full startup scan: {}", reason);
            None
        }
    };

    // Off the main task, so a stop is handled even if creating the stream still waits
    // for a folder (then the resume state is gone and the next start scans in full).
    let (stream_roots, stream_sink) = (roots.clone(), sink.clone());
    let started = or_stop(
        sigterm,
        heartbeat,
        tasks,
        tokio::task::spawn_blocking(move || {
            let _wait = access::begin(None, true);
            EventStream::start(&stream_roots, stream_sink, since, 0)
        }),
    )
    .await;
    // Without a stream the watcher still runs: nothing is watched until a retry on
    // the revalidate tick starts one (see `stream_down`).
    let (stream, stream_error) = match started {
        Some(Ok(stream)) => {
            debug!("File system event stream started");
            log_watch_summary("started", &entries);
            (stream, None)
        }
        Some(Err(e)) => (None, Some(e.to_string())),
        None => (None, Some("the task failed unexpectedly".to_string())),
    };
    let since = since.filter(|_| stream_error.is_none());

    let queue = match ScanQueue::start(Arc::new(RulesCell::new(ScanRules::new(&config)))) {
        Ok(queue) => queue,
        Err(e) => exit_fatal(
            &format!("Failed to start the scan threads ({e})"),
            heartbeat,
        ),
    };
    let mut active = Active {
        protect,
        config,
        entries,
        roots,
        stream,
        seen: (loaded.text, loaded.hash.clone()),
        epoch: 0,
        applied_hash: loaded.hash.clone(),
        root_inodes,
        replay: None,
        coverage_ok: false,
        last_full_scan: 0,
        dirty: Arc::new(AtomicBool::new(false)),
        stream_failed: false,
        reads_issued: 0,
        newest_read: 0,
    };
    if let Some(e) = stream_error {
        error!(
            "Failed to start the file system event stream: {}; not watching, retrying every {} s...",
            e,
            REVALIDATE_INTERVAL.as_secs()
        );
        stream_down(&mut active, "the event stream could not be started");
    }
    match (since, &saved) {
        (Some(_), Some(state)) => {
            info!("Resuming from the change history of the last run...");
            active.replay = Some(Replay {
                started: Instant::now(),
            });
            active.last_full_scan = state.last_full_scan;
        }
        _ => start_full_scan(&mut active, &queue),
    }
    (active, queue)
}

/// Run the watcher with `loaded`, read after `stamp` was taken.
pub(crate) async fn start_watcher(loaded: Loaded, stamp: ConfigStamp) {
    // Taken over first: a SIGTERM during setup is then handled while setup waits (see
    // `or_stop`) or once the event loop runs (a clean stop), instead of ending the
    // process with the startup scan's crash guard already counting this start.
    let mut sigterm = match signal(SignalKind::terminate()) {
        Ok(s) => Some(s),
        Err(e) => {
            warn!("Cannot handle SIGTERM: {}", e);
            None
        }
    };

    let (tx, mut rx) = mpsc::channel(fsevents::CHANNEL_CAPACITY);
    let sink = Sink {
        tx,
        overflow: Arc::new(AtomicBool::new(false)),
    };

    // Heartbeat and binary watchdog run while the watch folders are opened, which may
    // wait for the user to allow access. A config change or a replaced binary noticed
    // meanwhile is handled once the loop runs.
    // Holds the hash of the applied config, which the heartbeat publishes.
    let heartbeat = Arc::new(Mutex::new(loaded.hash.clone()));
    let config_changed = Arc::new(Notify::new());
    let binary_replaced = Arc::new(Notify::new());
    let mut tasks = Tasks {
        heartbeat: Some(spawn_heartbeat_task(
            heartbeat.clone(),
            config_changed.clone(),
            stamp,
        )),
        watchdog: spawn_binary_watchdog(heartbeat.clone(), binary_replaced.clone()),
    };
    tokio::spawn(async {
        tokio::time::sleep(restarts::STABLE_AFTER).await;
        events::off_workers(restarts::stable).await;
    });

    let (mut active, queue) = setup(loaded, &mut sigterm, &mut tasks, &sink, &heartbeat).await;

    // Config reads and path checks run off the event loop (canonicalize can stall on
    // network volumes); their results come back here.
    let (bg_tx, mut bg_rx) = mpsc::channel::<Background>(4);
    let mut revalidate_timer = tokio::time::interval(REVALIDATE_INTERVAL);
    // After a blocked loop, one revalidation, not one per missed tick.
    revalidate_timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
    revalidate_timer.tick().await;
    // One revalidation at a time; a request made while one runs is done right after.
    let revalidating = Arc::new(AtomicBool::new(false));
    let mut revalidate_again = false;

    let handling = Handling {
        queue: queue.clone(),
        // Conversions at once (see `MAX_CONCURRENT_TASKS`).
        semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_TASKS)),
        in_flight: Arc::new(AtomicUsize::new(0)),
        dirty: active.dirty.clone(),
        backlog: Arc::new(Backlog::default()),
        checks: Arc::new(FolderChecks::new()),
    };

    // Process events with debouncing to deduplicate rapid events on the same path.
    // The debounce tick runs only while events are pending, so an idle watcher does
    // not wake up for it; after a quiet spell the first tick is due at once (Skip), so
    // the first event waits for nothing.
    let mut pending = Pending::new();
    let mut debounce_timer = tokio::time::interval(DEBOUNCE_DURATION);
    debounce_timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // The rest of the regular work (see `housekeeping`) also runs without events.
    let mut housekeeping_timer = tokio::time::interval(HOUSEKEEPING_INTERVAL);
    housekeeping_timer.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            Some(batch) = rx.recv() => {
                // A watch root changed: check the entries now.
                if batch.iter().any(|e| e.has(fsevents::ROOT_CHANGED)) {
                    revalidate_timer.reset_immediately();
                }
                request_rescans(merge_batch(&mut pending, batch), &handling);
            }
            _ = debounce_timer.tick(), if !pending.is_empty() => {
                housekeeping(&mut active, &queue, &sink);
                let (_, rules) = queue.rules().snapshot();
                handle_pending(&mut pending, &rules, &handling);
            }
            _ = housekeeping_timer.tick() => {
                housekeeping(&mut active, &queue, &sink);
                // Here, not on every debounce tick: a burst need not prune each time.
                queue.forget_old();
            }
            _ = config_changed.notified() => {
                spawn_reload(&mut active, &handling, &bg_tx);
            }
            _ = revalidate_timer.tick() => {
                retry_stream(&mut active, &queue, &sink);
                if !spawn_revalidation(&active, &handling, &bg_tx, &revalidating) {
                    revalidate_again = true;
                }
            }
            Some(result) = bg_rx.recv() => {
                if matches!(result, Background::Revalidated { .. })
                    && std::mem::take(&mut revalidate_again)
                {
                    revalidate_timer.reset_immediately();
                }
                let ctx = Apply {
                    queue: &queue,
                    sink: &sink,
                    heartbeat: &heartbeat,
                    config_changed: &config_changed,
                };
                handle_background(&mut active, result, &ctx);
            }
            _ = async { sigterm.as_mut().unwrap().recv().await }, if sigterm.is_some() => {
                info!("Stopping...");
                shut_down(&heartbeat, &active, &handling, &mut rx, &mut pending, &sink).await;
                std::process::exit(crate::exit_code::STOP);
            }
            (name, e) = tasks.failure() => task_failed(name, e, &heartbeat),
            _ = binary_replaced.notified() => {
                info!("The watcher binary was replaced; restarting with the new one...");
                shut_down(&heartbeat, &active, &handling, &mut rx, &mut pending, &sink).await;
                binary::restart(sigterm.as_mut()).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_folders_give_inodes_and_watch_devices() {
        use nfd2nfc_core::config::PathAction;
        let temp = tempfile::TempDir::new().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        let meta = std::fs::metadata(&dir).unwrap();
        let entry = |p: &std::path::Path, action| ActiveEntry {
            canonical: p.to_path_buf(),
            action,
            dev: 0,
        };
        let missing = dir.join("missing");
        let entries = vec![
            entry(&dir, PathAction::Watch),
            entry(&missing, PathAction::WatchTopLevel),
            entry(&dir.join("ex"), PathAction::Exclude),
        ];
        let (inodes, devs) = entry_folders(&entries);
        assert_eq!(inodes[0], (entries[0].clone(), meta.ino()));
        assert_eq!(inodes[1].1, 0);
        // Exclude entries have no device in the resume check.
        assert_eq!(devs, vec![meta.dev(), u64::MAX]);
    }

    #[tokio::test]
    async fn a_failed_background_task_is_reported_by_name() {
        let pause = Duration::from_millis(100);
        // The watchdog ends normally (a replaced binary); the heartbeat panics later.
        let mut tasks = Tasks {
            heartbeat: Some(tokio::spawn(async move {
                tokio::time::sleep(pause).await;
                panic!("test panic");
            })),
            watchdog: Some(tokio::spawn(async {})),
        };
        let (name, e) = tasks.failure().await;
        assert_eq!(name, "heartbeat");
        assert!(e.is_panic());
        assert!(tasks.heartbeat.is_none() && tasks.watchdog.is_none());

        // Tasks that end normally, or none at all, never resolve.
        let mut tasks = Tasks {
            heartbeat: Some(tokio::spawn(async {})),
            watchdog: None,
        };
        assert!(tokio::time::timeout(pause, tasks.failure()).await.is_err());
        assert!(tasks.heartbeat.is_none());
        assert!(tokio::time::timeout(pause, tasks.failure()).await.is_err());
    }
}
