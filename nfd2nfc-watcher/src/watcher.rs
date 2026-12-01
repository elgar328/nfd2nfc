use crate::fsevents::{self, Batch, EventStream, Root, Sink, name_needs_conversion};
use crate::handler::{self, Handled};
use crate::resume::{self, ResumeState};
use crate::scanner::{Kind, ScanQueue, dropped_jobs, rescan_jobs};
use log::{debug, error, info, warn};
use nfd2nfc_core::config::{self, ActiveEntry, Config, PathAction};
use nfd2nfc_core::constants::{CONFIG_PATH, HEARTBEAT_INTERVAL, HEARTBEAT_PATH, PLIST_PATH};
use nfd2nfc_core::protect::ProtectRules;
use nfd2nfc_core::scan::{RulesCell, ScanJob, ScanRules, rules_fingerprint, with_inodes};
use nfd2nfc_core::utils::{CONFIG_HASH_INVALID, CONFIG_HASH_NONE, HeartbeatInfo, config_hash};
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::signal::unix::{SignalKind, signal};
use tokio::spawn;
use tokio::sync::{Notify, Semaphore, mpsc};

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
fn spawn_heartbeat_task(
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

/// What `merge_batch` found besides the merged paths: places where changes may have
/// gone unreported.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Merged {
    /// Dropped-event notices.
    pub dropped: Vec<PathBuf>,
    /// Watch roots that were moved, replaced or deleted.
    pub root_changed: Vec<PathBuf>,
}

impl Merged {
    pub fn is_empty(&self) -> bool {
        self.dropped.is_empty() && self.root_changed.is_empty()
    }
}

/// Merge a batch into the pending map.
///
/// Flags of the same path are OR-ed, so a later event never hides what an earlier
/// one reported. Every folder that was renamed, created or cloned is scanned later,
/// wherever it came from.
pub(crate) fn merge_batch(pending: &mut HashMap<PathBuf, Seen>, batch: Batch) -> Merged {
    let mut merged = Merged::default();
    for event in batch {
        if event.has(fsevents::DROPPED) {
            merged.dropped.push(event.path);
            continue;
        }
        if event.has(fsevents::ROOT_CHANGED) {
            merged.root_changed.push(event.path);
            continue;
        }
        pending.entry(event.path).or_default().flags |= event.flags;
    }
    merged
}

/// Note that this run may have missed something, so its resume point must not be
/// saved (the next start scans in full).
fn mark_dirty(dirty: &AtomicBool, reason: &str) {
    if !dirty.swap(true, Ordering::AcqRel) {
        debug!("The next start will scan in full: {}", reason);
    }
}

/// Clears the flag when dropped, also when the task panics.
struct ClearOnDrop(Arc<AtomicBool>);

impl Drop for ClearOnDrop {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Counts a task from before it is spawned until it ends. A task that ends without
/// calling `done` (it panicked or was cancelled) marks the run dirty: its work may
/// be unfinished.
struct InFlight {
    count: Arc<AtomicUsize>,
    dirty: Arc<AtomicBool>,
    done: bool,
}

impl InFlight {
    fn new(h: &Handling) -> InFlight {
        h.in_flight.fetch_add(1, Ordering::AcqRel);
        InFlight {
            count: h.in_flight.clone(),
            dirty: h.dirty.clone(),
            done: false,
        }
    }

    fn done(mut self) {
        self.done = true;
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        // Marked before the count drops, which `resume_state` reads first.
        if !self.done {
            mark_dirty(&self.dirty, "a task ended unexpectedly");
        }
        self.count.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Run blocking work off the event loop, counted as in flight.
fn spawn_counted(h: &Handling, f: impl FnOnce() + Send + 'static) {
    let in_flight = InFlight::new(h);
    tokio::task::spawn_blocking(move || {
        f();
        in_flight.done();
    });
}

/// What event handling needs besides the rules.
pub(crate) struct Handling {
    pub queue: ScanQueue,
    pub semaphore: Arc<Semaphore>,
    pub in_flight: Arc<AtomicUsize>,
    pub dirty: Arc<AtomicBool>,
}

/// A folder that may have arrived, to be checked off the event loop:
/// (path, reported as created only).
type ArrivalCheck = (PathBuf, bool);

/// Handle the merged events of one path. Returns a folder to check for an arrival
/// scan (it touches the disk, so the caller batches these off the event loop).
#[must_use]
fn process_path(
    path: PathBuf,
    seen: Seen,
    rules: &ScanRules,
    h: &Handling,
) -> Option<ArrivalCheck> {
    let queue = &h.queue;
    let flags = seen.flags;
    let arrived = flags & fsevents::IS_DIR != 0
        && flags & (fsevents::CREATED | fsevents::RENAMED | fsevents::CLONED) != 0;
    let created_only =
        flags & fsevents::CREATED != 0 && flags & (fsevents::RENAMED | fsevents::CLONED) == 0;
    // Its contents are scanned where a watch rule applies inside it (a top-level
    // entry's own folder, replaced at the same path, gets its direct items scanned).
    let scan_inside = arrived && rules.governing(&path).is_some_and(|e| e.action.is_watch());

    let needs = name_needs_conversion(&path);
    if needs && config::kept_for_entry(&path, rules.entries(), rules.protect()) {
        config::note_kept_folder(&path);
    }
    if needs && config::should_convert(&path, rules.entries(), rules.protect()) {
        let sem = h.semaphore.clone();
        let queue = queue.clone();
        let dirty = h.dirty.clone();
        let in_flight = InFlight::new(h);
        spawn(async move {
            let _permit = sem.acquire_owned().await.unwrap();
            // The rules are checked again right before renaming: they may have
            // changed while this task waited.
            let handled = handler::handle_event(path.clone(), queue.rules().clone()).await;
            if let Handled::Unchanged { failed: true } = handled {
                mark_dirty(&dirty, "a name could not be converted");
            }
            if scan_inside {
                let queue = queue.clone();
                let arrived = match handled {
                    Handled::Renamed(new) => Some(new),
                    // Not renamed (e.g. skipped): its contents still need a look.
                    Handled::Unchanged { .. } => Some(path),
                    Handled::Gone => None,
                };
                if let Some(dir) = arrived {
                    let _ = tokio::task::spawn_blocking(move || {
                        queue.request_arrival(dir, created_only)
                    })
                    .await;
                }
            }
            in_flight.done();
        });
        None
    } else if scan_inside {
        Some((path, created_only))
    } else {
        None
    }
}

/// Queue arrival scans for the folders that still exist, off the event loop.
fn spawn_arrival_checks(checks: Vec<ArrivalCheck>, h: &Handling) {
    if checks.is_empty() {
        return;
    }
    let queue = h.queue.clone();
    spawn_counted(h, move || {
        for (path, created_only) in checks {
            if std::fs::symlink_metadata(&path).is_ok() {
                queue.request_arrival(path, created_only);
            }
        }
    });
}

/// Queue rescans for places where changes may have gone unreported, off the event
/// loop (finding the jobs looks at the disk).
fn spawn_rescans(merged: Merged, h: &Handling) {
    if merged.is_empty() {
        return;
    }
    let queue = h.queue.clone();
    spawn_counted(h, move || {
        let (_, rules) = queue.rules().snapshot();
        let jobs = merged
            .dropped
            .iter()
            .flat_map(|p| dropped_jobs(p, &rules))
            .chain(
                merged
                    .root_changed
                    .iter()
                    .flat_map(|p| rescan_jobs(Some(p), &rules)),
            );
        for job in jobs {
            queue.request(job, Kind::Rescan);
        }
    });
}

// === Startup scan bookkeeping ===

/// Consecutive starts whose startup scan neither finished nor ended in a clean stop.
fn startup_marker_path() -> PathBuf {
    HEARTBEAT_PATH.with_file_name("startup-scan")
}

fn read_unfinished_starts() -> u32 {
    std::fs::read_to_string(startup_marker_path())
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

fn write_unfinished_starts(n: u32) {
    let _ = std::fs::write(startup_marker_path(), n.to_string());
}

/// Whether to run the startup scan. After two starts in a row that ended without
/// finishing it (likely crashes during the scan), one start skips it.
fn begin_startup_scan() -> bool {
    let n = read_unfinished_starts();
    if n >= 2 {
        warn!(
            "Skipping the startup scan: the last {} starts ended before it finished.",
            n
        );
        write_unfinished_starts(0);
        return false;
    }
    write_unfinished_starts(n + 1);
    true
}

fn end_startup_scan() {
    write_unfinished_starts(0);
}

/// A config read from disk.
pub(crate) struct Loaded {
    pub config: Config,
    /// The file text (`None` when there is no file).
    pub text: Option<String>,
    /// Hash published in the heartbeat when this config is applied.
    pub hash: String,
    pub error: Option<String>,
}

pub(crate) fn load_config_file(path: &Path) -> Loaded {
    match std::fs::read_to_string(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Loaded {
            config: Config::default(),
            text: None,
            hash: CONFIG_HASH_NONE.to_string(),
            error: None,
        },
        Err(e) => Loaded {
            config: Config::default(),
            text: None,
            hash: CONFIG_HASH_INVALID.to_string(),
            error: Some(e.to_string()),
        },
        Ok(text) => match config::parse_config_text(&text) {
            Ok((config, _)) => Loaded {
                config,
                hash: config_hash(&text),
                text: Some(text),
                error: None,
            },
            Err(e) => Loaded {
                config: Config::default(),
                hash: CONFIG_HASH_INVALID.to_string(),
                text: Some(text),
                error: Some(e.to_string()),
            },
        },
    }
}

pub(crate) fn heartbeat_text(hash: &str) -> String {
    HeartbeatInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        config_hash: hash.to_string(),
    }
    .to_text()
}

/// A history replay in progress (the start resumes from the last run).
struct Replay {
    started: Instant,
}

/// The config the watcher works with, and the event stream for its paths.
struct Active {
    config: Config,
    entries: Vec<ActiveEntry>,
    protect: ProtectRules,
    roots: Vec<Root>,
    stream: Option<EventStream>,
    /// Text and hash of the config file last read, applied or not. The hash tells a
    /// read error (`CONFIG_HASH_INVALID`) from a missing file (`CONFIG_HASH_NONE`),
    /// which both have no text.
    seen: (Option<String>, String),
    /// Bumped whenever a config is applied. Background results carry the epoch they
    /// started from, so a result computed from an older state is never applied over
    /// a newer one.
    epoch: u64,
    /// Hash of the applied config text (as published in the heartbeat).
    applied_hash: String,
    /// Applied entries with the inode of their folder when they were applied.
    root_inodes: Vec<(ActiveEntry, u64)>,
    replay: Option<Replay>,
    /// Every watched folder was covered this run: by a full startup scan, or by the
    /// replayed history.
    coverage_ok: bool,
    /// When the last full startup scan was requested (unix seconds).
    last_full_scan: u64,
    /// Something may have been missed this run (see `mark_dirty`).
    dirty: Arc<AtomicBool>,
    /// The last attempt to point the stream at the watched folders failed.
    stream_failed: bool,
}

impl Active {
    /// The resume point of the current stream.
    fn latest_id(&self) -> u64 {
        self.stream
            .as_ref()
            .map(|s| s.progress().latest_id.load(Ordering::Acquire))
            .unwrap_or(0)
    }
}

/// Entries with the inode of their folder (see `with_inodes`).
type RootInodes = Vec<(ActiveEntry, u64)>;

/// Results of work done off the event loop, with the inodes of the config's entry
/// folders and the epoch they started from.
enum Background {
    /// The config file was read again.
    Reloaded(Loaded, RootInodes, u64),
    /// The applied config with its paths checked again on disk.
    Revalidated(Config, RootInodes, u64),
}

/// Shared handles the background results are applied with.
struct Apply<'a> {
    queue: &'a ScanQueue,
    sink: &'a Sink,
    heartbeat: &'a Mutex<String>,
    config_changed: &'a Notify,
}

fn handle_background(active: &mut Active, result: Background, ctx: &Apply) {
    match result {
        Background::Reloaded(_, _, epoch) if epoch != active.epoch => {
            // Read while another config was being applied: read the file again.
            ctx.config_changed.notify_one();
        }
        Background::Reloaded(loaded, inodes, _) => {
            if (&loaded.text, &loaded.hash) == (&active.seen.0, &active.seen.1) {
                return;
            }
            active.seen = (loaded.text, loaded.hash.clone());
            match loaded.error {
                Some(e) => warn!("Config not reloaded, keeping the current one: {}", e),
                None => {
                    apply_config(
                        active,
                        loaded.config,
                        inodes,
                        ctx.queue,
                        ctx.sink,
                        "reloaded config",
                    );
                    active.applied_hash = loaded.hash.clone();
                    *ctx.heartbeat.lock().unwrap_or_else(|e| e.into_inner()) =
                        heartbeat_text(&loaded.hash);
                }
            }
        }
        // Checked against a config that has been replaced since: drop it.
        Background::Revalidated(_, _, epoch) if epoch != active.epoch => {}
        Background::Revalidated(config, inodes, _) => {
            // Without a rule change, a watch folder may still have been replaced.
            rescan_replaced_folders(active, &inodes, ctx.queue);
            active.root_inodes = inodes.clone();
            let entries: HashSet<ActiveEntry> = config.active_entries().into_iter().collect();
            let current: HashSet<ActiveEntry> = active.entries.iter().cloned().collect();
            let protect = config.watch_protect_rules();
            let protect_changed =
                active.protect.loses_any(&protect) || protect.loses_any(&active.protect);
            if entries != current || protect_changed {
                apply_config(
                    active,
                    config,
                    inodes,
                    ctx.queue,
                    ctx.sink,
                    "updated watch paths",
                );
            }
        }
    }
}

/// Rescan entries that are kept but whose folder is another one now (same path, new
/// inode): changes in the new folder were not reported to the old one's stream.
/// Their inodes may only be recorded with a scan, since the resume fingerprint
/// would otherwise accept the new folder as already covered.
fn rescan_replaced_folders(active: &Active, inodes: &RootInodes, queue: &ScanQueue) {
    for (entry, ino) in inodes {
        let replaced = *ino != 0
            && active
                .root_inodes
                .iter()
                .any(|(old, old_ino)| old == entry && old_ino != ino);
        if !replaced {
            continue;
        }
        let job = match entry.action {
            PathAction::Watch => ScanJob::Tree(entry.canonical.clone()),
            PathAction::WatchTopLevel => ScanJob::Children(entry.canonical.clone()),
            PathAction::Exclude => continue,
        };
        debug!(
            "Watch folder replaced: {}",
            nfd2nfc_core::utils::abbreviate_home_path(&entry.canonical)
        );
        queue.request(job, Kind::Rescan);
    }
}

/// How often the applied entries are checked against the disk (renamed or removed
/// folders, a watch path that appeared).
const REVALIDATE_INTERVAL: Duration = Duration::from_secs(5);

/// Folders between `dir` and the watch folder governing it (exclusive), nearest first.
fn ancestors_below_root(dir: &Path, rules: &ScanRules) -> Vec<PathBuf> {
    let Some(parent) = dir.parent() else {
        return Vec::new();
    };
    let Some(root) = rules.governing(parent).map(|e| e.canonical.clone()) else {
        return Vec::new();
    };
    dir.ancestors()
        .skip(1)
        .take_while(|a| *a != root && a.starts_with(&root))
        .map(Path::to_path_buf)
        .collect()
}

/// Request the full startup scan (all watched folders), unless the crash guard
/// skips it. Covers this run when it is requested.
fn start_full_scan(active: &mut Active, queue: &ScanQueue) {
    let (_, rules) = queue.rules().snapshot();
    let jobs = rules.startup_jobs();
    if jobs.is_empty() || !begin_startup_scan() {
        return;
    }
    for job in jobs {
        queue.request(job, Kind::Startup);
    }
    queue.on_startup_done(end_startup_scan);
    active.coverage_ok = true;
    active.last_full_scan = resume::unix_now();
}

/// Give up on the history replay and fall back to a normal start. With
/// `restart_stream`, the stream is replaced by one that only sends new events (the
/// old one is abandoned, so its remaining history is never processed).
fn abort_replay(
    active: &mut Active,
    queue: &ScanQueue,
    sink: &Sink,
    reason: &str,
    restart_stream: bool,
) {
    if active.replay.take().is_none() {
        return;
    }
    warn!(
        "Not using the change history ({}). Scanning watch paths.",
        reason
    );
    mark_dirty(&active.dirty, "the change history was not used to the end");
    if restart_stream {
        let latest = active.latest_id();
        match EventStream::start(&active.roots, sink.clone(), None, latest) {
            Ok(stream) => {
                if let Some(old) = std::mem::replace(&mut active.stream, stream) {
                    old.abandon();
                }
            }
            Err(e) => {
                error!("Failed to restart the file system event stream: {}", e);
                mark_dirty(&active.dirty, "the event stream could not be restarted");
            }
        }
    }
    start_full_scan(active, queue);
}

/// Point the event stream at `roots`. Returns `None` if the new stream could not be
/// started (the old one keeps running), else whether a history replay was cut short
/// (the caller then aborts it).
///
/// The new stream starts before the old one stops and picks up where FSEvents is now
/// (see `EventStream::start_replacement`). The old one is flushed and stopped before
/// this returns, so its events are in the channel before anything newer. Only during
/// a replay is the old stream abandoned instead, since it may still hold a long
/// history; the replay is then given up.
fn replace_stream(active: &mut Active, roots: Vec<Root>, sink: &Sink) -> Option<bool> {
    match EventStream::start_replacement(&roots, sink.clone()) {
        Ok(stream) => {
            let old = std::mem::replace(&mut active.stream, stream);
            let mut replay_cut = false;
            if active.replay.is_some() {
                if let Some(old) = old {
                    old.abandon();
                }
                replay_cut = true;
            } else {
                drop(old);
            }
            active.roots = roots;
            if std::mem::take(&mut active.stream_failed) {
                info!("The file system event stream follows the watch paths again.");
            }
            Some(replay_cut)
        }
        Err(e) => {
            if !std::mem::replace(&mut active.stream_failed, true) {
                error!(
                    "Failed to update the file system event stream: {}. Retrying.",
                    e
                );
            }
            mark_dirty(&active.dirty, "the event stream could not be updated");
            None
        }
    }
}

/// After a failed stream update, try again to watch the applied paths. Folders that
/// get watched only now are rescanned (changes since the config was applied were not
/// reported).
fn retry_stream(active: &mut Active, queue: &ScanQueue, sink: &Sink) {
    let roots = watch_roots(&active.entries);
    if roots == active.roots {
        return;
    }
    let before = active.roots.clone();
    let Some(replay_cut) = replace_stream(active, roots, sink) else {
        return;
    };
    for root in active.roots.iter().filter(|r| !before.contains(r)) {
        let job = if root.recursive {
            ScanJob::Tree(root.path.clone())
        } else {
            ScanJob::Children(root.path.clone())
        };
        queue.request(job, Kind::Rescan);
    }
    if replay_cut {
        abort_replay(active, queue, sink, "the watched folders changed", false);
    }
}

/// Switch to `config`: update the stream if the watched folders changed, install the
/// new rules, and scan only where the rules changed. `root_inodes` are the config's
/// entries with their inodes, looked up off the event loop.
fn apply_config(
    active: &mut Active,
    config: Config,
    root_inodes: RootInodes,
    queue: &ScanQueue,
    sink: &Sink,
    event: &str,
) {
    let entries = config.active_entries();
    let protect = config.watch_protect_rules();
    let roots = watch_roots(&entries);
    let mut replay_cut = false;
    if roots != active.roots {
        replay_cut = replace_stream(active, roots, sink).unwrap_or(false);
    }

    let old: HashSet<&ActiveEntry> = active.entries.iter().collect();
    let new: HashSet<&ActiveEntry> = entries.iter().collect();
    let mut changed: Vec<PathBuf> = old
        .symmetric_difference(&new)
        .map(|e| e.canonical.clone())
        .collect();
    changed.sort();
    changed.dedup();
    // A name rule that went away may matter anywhere; a path rule only at its path
    // (an exclude whose folder comes and goes must not cost a full rescan).
    let unprotected_names = active.protect.loses_name(&protect);
    let unprotected_paths: Vec<PathBuf> = active
        .protect
        .lost_paths(&protect)
        .into_iter()
        .filter(|p| {
            entries
                .iter()
                .any(|e| e.action.is_watch() && p != &e.canonical && p.starts_with(&e.canonical))
        })
        .collect();

    queue
        .rules()
        .replace(ScanRules::from_parts(entries.clone(), protect.clone()));
    let (_, rules) = queue.rules().snapshot();
    for dir in &changed {
        queue.request(ScanJob::Tree(dir.clone()), Kind::Config);
        queue.request(ScanJob::Name(dir.clone()), Kind::Config);
        // Folders on the way were kept as they were while they held an entry.
        for a in ancestors_below_root(dir, &rules) {
            queue.request(ScanJob::Name(a), Kind::Config);
        }
    }
    if unprotected_names {
        for job in rules.startup_jobs() {
            queue.request(job, Kind::Config);
        }
    } else {
        for dir in unprotected_paths {
            queue.request(ScanJob::Tree(dir.clone()), Kind::Config);
            queue.request(ScanJob::Name(dir), Kind::Config);
        }
    }

    log_watch_summary(event, &entries);
    rescan_replaced_folders(active, &root_inodes, queue);
    active.root_inodes = root_inodes;
    active.config = config;
    active.entries = entries;
    active.protect = protect;
    active.epoch += 1;
    if replay_cut {
        abort_replay(active, queue, sink, "the watched folders changed", false);
    }
}

/// Check the replay after each debounce tick: finished, or time to give up.
fn check_replay(active: &mut Active, queue: &ScanQueue, sink: &Sink) {
    let Some(replay) = &active.replay else {
        return;
    };
    let Some(progress) = active.stream.as_ref().map(|s| s.progress().clone()) else {
        abort_replay(active, queue, sink, "no event stream", false);
        return;
    };
    let events = progress.raw_events.load(Ordering::Acquire);
    if progress.history_done.load(Ordering::Acquire) {
        info!(
            "Caught up on changes since the last run: {} events in {:.1}s",
            events,
            replay.started.elapsed().as_secs_f64()
        );
        active.replay = None;
        active.coverage_ok = true;
    } else if progress.ids_wrapped.load(Ordering::Acquire) {
        abort_replay(active, queue, sink, "event ids wrapped around", true);
    } else if events > resume::HISTORY_MAX_EVENTS {
        abort_replay(
            active,
            queue,
            sink,
            "too many changes since the last run",
            true,
        );
    } else if replay.started.elapsed() > resume::HISTORY_TIMEOUT {
        abort_replay(active, queue, sink, "the history took too long", true);
    }
}

/// The resume point to save if everything up to it has been handled, else `None`.
fn resume_state(
    active: &Active,
    h: &Handling,
    rx: &mpsc::Receiver<Batch>,
    pending: &HashMap<PathBuf, Seen>,
    sink: &Sink,
) -> Option<ResumeState> {
    if !active.coverage_ok || active.dirty.load(Ordering::Acquire) || h.queue.dirty() {
        return None;
    }
    // Snapshot first: anything checked below was delivered no later than this id.
    let event_id = active.latest_id();
    // Rename tasks request their arrival scans before they end, so check them
    // before the queue.
    let quiet = h.in_flight.load(Ordering::Acquire) == 0
        && rx.is_empty()
        && pending.is_empty()
        && h.queue.is_idle()
        && !sink.overflow.load(Ordering::Acquire)
        && active.replay.is_none();
    if !quiet {
        return None;
    }
    // Read again: a rename task marks the run dirty before it stops counting as in
    // flight, and a scan before its lane goes idle, so a failure that finished
    // during the checks above is seen here.
    if active.dirty.load(Ordering::Acquire) || h.queue.dirty() {
        return None;
    }
    let (_, uuid) = resume::data_volume()?;
    Some(ResumeState {
        version: resume::build_id()?.to_string(),
        config_hash: active.applied_hash.clone(),
        rules_fingerprint: rules_fingerprint(&active.root_inodes, &active.protect),
        uuid,
        event_id,
        last_full_scan: active.last_full_scan,
    })
}

/// Stopping: finish pending work for a moment and save the resume point if
/// everything was handled; otherwise make sure the next start scans in full.
async fn save_on_stop(
    active: &Active,
    h: &Handling,
    rx: &mut mpsc::Receiver<Batch>,
    pending: &mut HashMap<PathBuf, Seen>,
    sink: &Sink,
) {
    // Nothing to wait for when saving is already ruled out.
    if active.replay.is_some()
        || !active.coverage_ok
        || active.dirty.load(Ordering::Acquire)
        || h.queue.dirty()
        || resume::build_id().is_none()
        || resume::data_volume().is_none()
    {
        resume::discard();
        return;
    }
    let deadline = Instant::now() + resume::DRAIN_TIMEOUT;
    loop {
        // Events were lost: there is no point in waiting.
        if sink.overflow.load(Ordering::Acquire) {
            debug!("Not saving the change history position: events were dropped.");
            resume::discard();
            return;
        }
        let (_, rules) = h.queue.rules().snapshot();
        while let Ok(batch) = rx.try_recv() {
            if !merge_batch(pending, batch).is_empty() {
                mark_dirty(&h.dirty, "events arrived while stopping");
            }
        }
        let checks = pending
            .drain()
            .filter_map(|(path, seen)| process_path(path, seen, &rules, h))
            .collect();
        spawn_arrival_checks(checks, h);
        if active.dirty.load(Ordering::Acquire) || h.queue.dirty() {
            debug!("Not saving the change history position: something went wrong.");
            resume::discard();
            return;
        }
        if let Some(state) = resume_state(active, h, rx, pending, sink) {
            match resume::save(&state) {
                Ok(()) => debug!("Saved the change history position for the next start."),
                Err(e) => {
                    warn!("Failed to save the change history position: {}", e);
                    resume::discard();
                }
            }
            return;
        }
        if Instant::now() >= deadline {
            debug!("Not saving the change history position: work was still pending.");
            resume::discard();
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Run the watcher with `loaded`, read after `stamp` was taken.
pub async fn start_watcher(loaded: Loaded, stamp: ConfigStamp) {
    let (tx, mut rx) = mpsc::channel(fsevents::CHANNEL_CAPACITY);
    let sink = Sink {
        tx,
        overflow: Arc::new(AtomicBool::new(false)),
    };

    let config = loaded.config;
    let entries = config.active_entries();
    let roots = watch_roots(&entries);
    let root_inodes = with_inodes(&entries);
    let protect = config.watch_protect_rules();

    // Resume from the last run's change history when nothing is uncertain.
    let saved = resume::take();
    let fingerprint = rules_fingerprint(&root_inodes, &protect);
    let entry_devs = entries
        .iter()
        .filter(|e| e.action.is_watch())
        .map(|e| {
            std::fs::metadata(&e.canonical)
                .map(|m| m.dev())
                .unwrap_or(u64::MAX)
        })
        .collect();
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
            debug!("Full startup scan: {}.", reason);
            None
        }
    };

    let stream = match EventStream::start(&roots, sink.clone(), since, 0) {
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

    let heartbeat = Arc::new(Mutex::new(heartbeat_text(&loaded.hash)));
    let config_changed = Arc::new(Notify::new());
    spawn_heartbeat_task(heartbeat.clone(), config_changed.clone(), stamp);
    spawn_binary_watchdog();

    let queue = ScanQueue::start(Arc::new(RulesCell::new(ScanRules::new(&config))));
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
    };
    match (since, &saved) {
        (Some(_), Some(state)) => {
            info!("Resuming from the change history of the last run.");
            active.replay = Some(Replay {
                started: Instant::now(),
            });
            active.last_full_scan = state.last_full_scan;
        }
        _ => start_full_scan(&mut active, &queue),
    }

    let mut sigterm = match signal(SignalKind::terminate()) {
        Ok(s) => Some(s),
        Err(e) => {
            warn!("Cannot handle SIGTERM: {}", e);
            None
        }
    };

    // Config reads and path checks run off the event loop (canonicalize can stall on
    // network volumes); their results come back here.
    let (bg_tx, mut bg_rx) = mpsc::channel::<Background>(4);
    let mut revalidate_timer = tokio::time::interval(REVALIDATE_INTERVAL);
    revalidate_timer.tick().await;
    let mut revalidate_now = false;
    // One revalidation at a time; a request made while one runs is done right after.
    let revalidating = Arc::new(AtomicBool::new(false));
    let mut revalidate_again = false;

    let handling = Handling {
        queue: queue.clone(),
        // Limit the number of concurrently executing tasks using a semaphore.
        semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_TASKS)),
        in_flight: Arc::new(AtomicUsize::new(0)),
        dirty: active.dirty.clone(),
    };

    // Process events with debouncing to deduplicate rapid events on the same path.
    let mut pending: HashMap<PathBuf, Seen> = HashMap::new();
    let mut debounce_timer = tokio::time::interval(DEBOUNCE_DURATION);

    loop {
        tokio::select! {
            Some(batch) = rx.recv() => {
                revalidate_now |= batch.iter().any(|e| e.has(fsevents::ROOT_CHANGED));
                spawn_rescans(merge_batch(&mut pending, batch), &handling);
            }
            _ = debounce_timer.tick() => {
                LOOP_TICKS.fetch_add(1, Ordering::Relaxed);
                let (_, rules) = queue.rules().snapshot();
                if sink.overflow.swap(false, Ordering::AcqRel) {
                    warn!("Too many file system events at once. Rescanning watch paths.");
                    mark_dirty(&active.dirty, "file system events were dropped");
                    abort_replay(&mut active, &queue, &sink, "too many events at once", true);
                    for job in rescan_jobs(None, &rules) {
                        queue.request(job, Kind::Rescan);
                    }
                }
                let checks = pending
                    .drain()
                    .filter_map(|(path, seen)| process_path(path, seen, &rules, &handling))
                    .collect();
                spawn_arrival_checks(checks, &handling);
                check_replay(&mut active, &queue, &sink);
                if std::mem::take(&mut revalidate_now) {
                    revalidate_timer.reset_immediately();
                }
            }
            _ = config_changed.notified() => {
                let tx = bg_tx.clone();
                let epoch = active.epoch;
                spawn_counted(&handling, move || {
                    let loaded = load_config_file(&CONFIG_PATH);
                    let inodes = with_inodes(&loaded.config.active_entries());
                    let _ = tx.blocking_send(Background::Reloaded(loaded, inodes, epoch));
                });
            }
            _ = revalidate_timer.tick() => {
                retry_stream(&mut active, &queue, &sink);
                if revalidating.swap(true, Ordering::AcqRel) {
                    revalidate_again = true;
                } else {
                    let tx = bg_tx.clone();
                    let epoch = active.epoch;
                    let mut config = active.config.clone();
                    let busy = ClearOnDrop(revalidating.clone());
                    spawn_counted(&handling, move || {
                        config.refresh_statuses();
                        let inodes = with_inodes(&config.active_entries());
                        // Cleared before the result is sent, so the next one can start
                        // as soon as this result is seen.
                        drop(busy);
                        let _ = tx.blocking_send(Background::Revalidated(config, inodes, epoch));
                    });
                }
            }
            Some(result) = bg_rx.recv() => {
                if matches!(result, Background::Revalidated(..))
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
                info!("Stopping.");
                {
                    let _heartbeat = heartbeat.lock().unwrap_or_else(|e| e.into_inner());
                    STOPPING.store(true, Ordering::Release);
                    let _ = std::fs::remove_file(&*HEARTBEAT_PATH);
                }
                save_on_stop(&active, &handling, &mut rx, &mut pending, &sink).await;
                end_startup_scan();
                std::process::exit(0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsevents::{CREATED, IS_DIR, MUST_SCAN_SUBDIRS, RENAMED, ROOT_CHANGED, RawEvent};
    use nfd2nfc_core::protect::ProtectRules;

    fn ev(path: &Path, flags: u32, id: u64) -> RawEvent {
        RawEvent {
            path: path.to_path_buf(),
            flags,
            id,
        }
    }

    fn test_sink() -> Sink {
        let (tx, _rx) = mpsc::channel(8);
        Sink {
            tx,
            overflow: Arc::new(AtomicBool::new(false)),
        }
    }

    fn empty_active(epoch: u64) -> Active {
        Active {
            config: Config::default(),
            entries: Vec::new(),
            protect: ProtectRules::empty(),
            roots: Vec::new(),
            stream: None,
            seen: (None, String::new()),
            epoch,
            applied_hash: String::new(),
            root_inodes: Vec::new(),
            replay: None,
            coverage_ok: false,
            last_full_scan: 0,
            dirty: Arc::new(AtomicBool::new(false)),
            stream_failed: false,
        }
    }

    fn config_of(paths: &[(&Path, PathAction)], protect: &[&str]) -> Config {
        let mut config = Config {
            paths: paths
                .iter()
                .map(|(p, a)| config::PathEntry::new(p.to_path_buf(), *a))
                .collect(),
            protect: protect
                .iter()
                .map(|p| nfd2nfc_core::protect::ProtectPattern::new(p))
                .collect(),
        };
        config.refresh_statuses();
        config
    }

    /// Apply `config` on top of `active` with a fresh queue; returns the jobs it asked for.
    fn jobs_after_apply(active: &mut Active, config: Config, sink: &Sink) -> Vec<String> {
        let queue = ScanQueue::new(Arc::new(RulesCell::new(ScanRules::from_parts(
            active.entries.clone(),
            active.protect.clone(),
        ))));
        let inodes = with_inodes(&config.active_entries());
        apply_config(active, config, inodes, &queue, sink, "test");
        queue.pending_jobs()
    }

    #[test]
    fn exclude_folder_coming_and_going_needs_no_full_rescan() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let ex = root.join("ex");
        let sink = test_sink();
        let mut active = empty_active(0);
        let paths = [
            (root.as_path(), PathAction::Watch),
            (ex.as_path(), PathAction::Exclude),
        ];
        jobs_after_apply(&mut active, config_of(&paths, &["*.foo"]), &sink);
        let root_job = format!("{:?}", ScanJob::Tree(root.clone()));

        std::fs::create_dir(&ex).unwrap();
        let jobs = jobs_after_apply(&mut active, config_of(&paths, &["*.foo"]), &sink);
        assert!(!jobs.contains(&root_job), "{jobs:?}");
        assert!(jobs.contains(&format!("{:?}", ScanJob::Tree(ex.clone()))));

        std::fs::remove_dir(&ex).unwrap();
        let jobs = jobs_after_apply(&mut active, config_of(&paths, &["*.foo"]), &sink);
        assert!(!jobs.contains(&root_job), "{jobs:?}");

        // Losing a name pattern still rescans every watch folder.
        let jobs = jobs_after_apply(&mut active, config_of(&paths, &[]), &sink);
        assert!(jobs.contains(&root_job), "{jobs:?}");
    }

    #[test]
    fn stale_background_results_are_not_applied() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        let sink = test_sink();
        let queue = ScanQueue::new(Arc::new(RulesCell::new(ScanRules::new(&Config::default()))));
        let heartbeat = Mutex::new(String::new());
        let config_changed = Notify::new();
        let ctx = Apply {
            queue: &queue,
            sink: &sink,
            heartbeat: &heartbeat,
            config_changed: &config_changed,
        };
        let mut active = empty_active(3);
        let mut watching = Config {
            paths: vec![config::PathEntry::new(dir.clone(), PathAction::Watch)],
            protect: Vec::new(),
        };
        watching.refresh_statuses();

        // Started before the last apply (epoch 2): ignored.
        handle_background(
            &mut active,
            Background::Revalidated(watching.clone(), Vec::new(), 2),
            &ctx,
        );
        assert!(active.entries.is_empty());
        assert_eq!(active.epoch, 3);

        // Current: applied, and the epoch moves on.
        handle_background(
            &mut active,
            Background::Revalidated(watching, Vec::new(), 3),
            &ctx,
        );
        assert_eq!(active.entries.len(), 1);
        assert_eq!(active.epoch, 4);
    }

    #[test]
    fn failed_stream_update_is_retried() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        let sink = test_sink();
        let config = config_of(&[(dir.as_path(), PathAction::Watch)], &[]);
        let queue = ScanQueue::new(Arc::new(RulesCell::new(ScanRules::new(&config))));
        // As left by a failed update: entries applied, the stream still on the old
        // (here: no) folders.
        let mut active = empty_active(0);
        active.entries = config.active_entries();
        active.stream_failed = true;
        retry_stream(&mut active, &queue, &sink);
        assert!(!active.stream_failed);
        assert!(active.stream.is_some());
        assert_eq!(active.roots, watch_roots(&active.entries));
        assert_eq!(
            queue.pending_jobs(),
            vec![format!("{:?}", ScanJob::Tree(dir.clone()))]
        );
        // Nothing left to retry.
        let queue = ScanQueue::new(Arc::new(RulesCell::new(ScanRules::new(&config))));
        retry_stream(&mut active, &queue, &sink);
        assert!(queue.pending_jobs().is_empty());
    }

    #[test]
    fn replaced_watch_folder_is_rescanned_before_its_inode_is_kept() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        let w = dir.join("w");
        std::fs::create_dir(&w).unwrap();
        let sink = test_sink();
        let mut active = empty_active(0);
        let config = config_of(&[(w.as_path(), PathAction::Watch)], &[]);
        jobs_after_apply(&mut active, config.clone(), &sink);
        let old = active.root_inodes.clone();

        // Same config, folder replaced.
        std::fs::rename(&w, dir.join("old")).unwrap();
        std::fs::create_dir(&w).unwrap();
        let queue = ScanQueue::new(Arc::new(RulesCell::new(ScanRules::new(&config))));
        let heartbeat = Mutex::new(String::new());
        let config_changed = Notify::new();
        let ctx = Apply {
            queue: &queue,
            sink: &sink,
            heartbeat: &heartbeat,
            config_changed: &config_changed,
        };
        let inodes = with_inodes(&config.active_entries());
        let epoch = active.epoch;
        handle_background(
            &mut active,
            Background::Revalidated(config.clone(), inodes.clone(), epoch),
            &ctx,
        );
        assert_ne!(active.root_inodes, old);
        assert_eq!(active.root_inodes, inodes);
        assert_eq!(
            queue.pending_jobs(),
            vec![format!("{:?}", ScanJob::Tree(w.clone()))]
        );

        // Nothing replaced: nothing to do.
        let queue = ScanQueue::new(Arc::new(RulesCell::new(ScanRules::new(&config))));
        let ctx = Apply {
            queue: &queue,
            ..ctx
        };
        handle_background(
            &mut active,
            Background::Revalidated(config, inodes, epoch),
            &ctx,
        );
        assert!(queue.pending_jobs().is_empty());
    }

    #[test]
    fn deleted_config_is_applied_after_a_read_error() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        let sink = test_sink();
        let queue = ScanQueue::new(Arc::new(RulesCell::new(ScanRules::new(&Config::default()))));
        let heartbeat = Mutex::new(String::new());
        let config_changed = Notify::new();
        let ctx = Apply {
            queue: &queue,
            sink: &sink,
            heartbeat: &heartbeat,
            config_changed: &config_changed,
        };
        let mut active = empty_active(0);
        apply_config(
            &mut active,
            config_of(&[(dir.as_path(), PathAction::Watch)], &[]),
            Vec::new(),
            &queue,
            &sink,
            "test",
        );
        let epoch = active.epoch;
        // The file cannot be read: kept as it is.
        let unreadable = Loaded {
            config: Config::default(),
            text: None,
            hash: CONFIG_HASH_INVALID.to_string(),
            error: Some("denied".to_string()),
        };
        handle_background(
            &mut active,
            Background::Reloaded(unreadable, Vec::new(), epoch),
            &ctx,
        );
        assert_eq!(active.entries.len(), 1);
        // Then it is deleted: no paths any more.
        let missing = Loaded {
            config: Config::default(),
            text: None,
            hash: CONFIG_HASH_NONE.to_string(),
            error: None,
        };
        handle_background(
            &mut active,
            Background::Reloaded(missing, Vec::new(), epoch),
            &ctx,
        );
        assert!(active.entries.is_empty());
        assert_eq!(active.applied_hash, CONFIG_HASH_NONE);
    }

    fn test_handling() -> Handling {
        Handling {
            queue: ScanQueue::new(Arc::new(RulesCell::new(ScanRules::new(&Config::default())))),
            semaphore: Arc::new(Semaphore::new(1)),
            in_flight: Arc::new(AtomicUsize::new(0)),
            dirty: Arc::new(AtomicBool::new(false)),
        }
    }

    #[test]
    fn finished_task_leaves_the_run_clean() {
        let h = test_handling();
        let in_flight = InFlight::new(&h);
        assert_eq!(h.in_flight.load(Ordering::Acquire), 1);
        in_flight.done();
        assert_eq!(h.in_flight.load(Ordering::Acquire), 0);
        assert!(!h.dirty.load(Ordering::Acquire));
    }

    #[test]
    fn panicking_blocking_task_marks_the_run_dirty() {
        let h = test_handling();
        let in_flight = InFlight::new(&h);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _in_flight = in_flight;
            panic!("test panic");
        }));
        assert!(result.is_err());
        assert_eq!(h.in_flight.load(Ordering::Acquire), 0);
        assert!(h.dirty.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn panicking_async_task_marks_the_run_dirty() {
        let h = test_handling();
        let in_flight = InFlight::new(&h);
        let task = spawn(async move {
            tokio::task::yield_now().await;
            if std::hint::black_box(true) {
                panic!("test panic");
            }
            in_flight.done();
        });
        assert!(task.await.is_err());
        assert_eq!(h.in_flight.load(Ordering::Acquire), 0);
        assert!(h.dirty.load(Ordering::Acquire));
    }

    #[test]
    fn ancestors_up_to_the_governing_watch_folder() {
        let rules = ScanRules::from_parts(
            vec![ActiveEntry {
                canonical: PathBuf::from("/w"),
                action: PathAction::Watch,
            }],
            ProtectRules::empty(),
        );
        assert_eq!(
            ancestors_below_root(Path::new("/w/a/b/removed"), &rules),
            vec![PathBuf::from("/w/a/b"), PathBuf::from("/w/a")]
        );
        assert!(ancestors_below_root(Path::new("/elsewhere/x"), &rules).is_empty());
    }

    #[test]
    fn merges_flags_and_collects_rescans() {
        let new = PathBuf::from("/w/new");
        let old = PathBuf::from("/w/old");
        let mut pending = HashMap::new();
        let merged = merge_batch(
            &mut pending,
            vec![
                ev(&new, CREATED, 1),
                ev(&new, IS_DIR, 2),
                ev(Path::new("/"), MUST_SCAN_SUBDIRS, 3),
                ev(Path::new("/w"), ROOT_CHANGED, 4),
                ev(&old, RENAMED | IS_DIR, 5),
                ev(&new, RENAMED | IS_DIR, 6),
            ],
        );
        assert_eq!(merged.dropped, vec![PathBuf::from("/")]);
        assert_eq!(merged.root_changed, vec![PathBuf::from("/w")]);
        assert_eq!(pending[&new].flags, CREATED | IS_DIR | RENAMED);
        // Both halves of a rename are kept; the new path gets its scan.
        assert_eq!(pending[&old].flags, RENAMED | IS_DIR);
    }
}
