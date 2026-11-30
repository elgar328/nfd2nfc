use crate::fsevents::{self, Batch, EventStream, Root, Sink};
use crate::handler::{self, Handled};
use crate::resume::{self, ResumeState};
use crate::scanner::{Kind, ScanQueue, rescan_jobs};
use log::{debug, error, info, warn};
use nfd2nfc_core::config::{self, ActiveEntry, Config, PathAction};
use nfd2nfc_core::constants::{CONFIG_PATH, HEARTBEAT_INTERVAL, HEARTBEAT_PATH, PLIST_PATH};
use nfd2nfc_core::protect::ProtectRules;
use nfd2nfc_core::scan::{RulesCell, ScanJob, ScanRules, rules_fingerprint, with_inodes};
use nfd2nfc_core::utils::{CONFIG_HASH_INVALID, CONFIG_HASH_NONE, HeartbeatInfo, config_hash};
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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

/// File identity used to notice config changes cheaply: (mtime, length, inode).
fn config_stamp() -> Option<(std::time::SystemTime, u64, u64)> {
    // Follows symlinks, so a linked config is watched through its target.
    let meta = std::fs::metadata(&*CONFIG_PATH).ok()?;
    Some((meta.modified().ok()?, meta.len(), meta.ino()))
}

/// Spawn the heartbeat task: rewrite the heartbeat file at a regular interval and
/// notify `config_changed` when the config file looks different.
/// Set when the watcher starts stopping: the heartbeat stops at once, so a restart
/// never mistakes the stopping process for the new one.
static STOPPING: AtomicBool = AtomicBool::new(false);

fn spawn_heartbeat_task(heartbeat: Arc<Mutex<String>>, config_changed: Arc<Notify>) {
    let heartbeat_dir = HEARTBEAT_PATH.parent().map(Path::to_path_buf);
    spawn(async move {
        let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
        let mut stamp = config_stamp();
        loop {
            interval.tick().await;
            if STOPPING.load(Ordering::Acquire) {
                return;
            }
            let text = heartbeat.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Err(e) = write_heartbeat(&text)
                && e.kind() == std::io::ErrorKind::NotFound
                && let Some(dir) = &heartbeat_dir
            {
                let _ = std::fs::create_dir_all(dir);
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
    /// The folder was renamed or moved within the same watch rule, so its contents
    /// were already handled where they came from.
    pub moved_within: bool,
}

/// Whether a folder moved from `old` to `new` stayed under the same watch rule and
/// out of protected places, so its contents need no scan.
fn moved_within_rule(old: &Path, new: &Path, rules: &ScanRules) -> bool {
    let (Some(a), Some(b)) = (rules.governing(old), rules.governing(new)) else {
        return false;
    };
    a == b
        && a.action == PathAction::Watch
        && rules.protect().check(&a.canonical, old).is_none()
        && rules.protect().check(&a.canonical, new).is_none()
}

/// What `merge_batch` found besides the merged paths.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Merged {
    /// Paths of dropped-event notices.
    pub dropped: Vec<PathBuf>,
    /// A folder rename was paired, so a scan was left out.
    pub paired: bool,
}

/// Merge a batch into the pending map.
///
/// Flags of the same path are OR-ed, so a later event never hides what an earlier
/// one reported. A folder rename shows up as two consecutive events (old path, then
/// new path); when both lie under the same rule the new path is marked as moved.
/// Replayed history is never paired: its order is not the order things happened.
pub(crate) fn merge_batch(
    pending: &mut HashMap<PathBuf, Seen>,
    batch: Batch,
    rules: &ScanRules,
) -> Merged {
    let mut merged = Merged::default();
    let is_dir_rename =
        |e: &fsevents::RawEvent| e.has(fsevents::RENAMED) && e.has(fsevents::IS_DIR);
    for (i, event) in batch.iter().enumerate() {
        if event.has(fsevents::DROPPED) {
            merged.dropped.push(event.path.clone());
            continue;
        }
        if event.has(fsevents::ROOT_CHANGED) {
            continue;
        }
        let moved_within = i > 0 && {
            let prev = &batch[i - 1];
            !prev.historical
                && !event.historical
                && is_dir_rename(prev)
                && is_dir_rename(event)
                && prev.id + 1 == event.id
                && std::fs::symlink_metadata(&prev.path).is_err()
                && std::fs::symlink_metadata(&event.path).is_ok()
                && moved_within_rule(&prev.path, &event.path, rules)
        };
        let seen = pending.entry(event.path.clone()).or_default();
        seen.flags |= event.flags;
        seen.moved_within |= moved_within;
        merged.paired |= moved_within;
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

/// Counts a rename task from before it is spawned until it ends.
struct InFlight(Arc<AtomicUsize>);

impl InFlight {
    fn new(counter: &Arc<AtomicUsize>) -> InFlight {
        counter.fetch_add(1, Ordering::AcqRel);
        InFlight(counter.clone())
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// What event handling needs besides the rules.
pub(crate) struct Handling {
    pub queue: ScanQueue,
    pub semaphore: Arc<Semaphore>,
    pub in_flight: Arc<AtomicUsize>,
    pub dirty: Arc<AtomicBool>,
}

fn name_needs_conversion(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| !n.is_ascii() && !nfd2nfc_core::is_nfc(n))
}

/// Handle the merged events of one path.
fn process_path(path: PathBuf, seen: Seen, rules: &ScanRules, h: &Handling) {
    let queue = &h.queue;
    let flags = seen.flags;
    let arrived = flags & fsevents::IS_DIR != 0
        && flags & (fsevents::CREATED | fsevents::RENAMED | fsevents::CLONED) != 0
        && !seen.moved_within;
    let created_only =
        flags & fsevents::CREATED != 0 && flags & (fsevents::RENAMED | fsevents::CLONED) == 0;
    // Its contents are scanned only where a recursive watch rule applies inside it.
    let scan_inside = arrived
        && rules
            .governing(&path)
            .is_some_and(|e| e.action == PathAction::Watch);

    let needs = name_needs_conversion(&path);
    if needs && config::kept_for_entry(&path, rules.entries(), rules.protect()) {
        config::note_kept_folder(&path);
    }
    if needs && config::should_convert(&path, rules.entries(), rules.protect()) {
        let sem = h.semaphore.clone();
        let queue = queue.clone();
        let dirty = h.dirty.clone();
        let in_flight = InFlight::new(&h.in_flight);
        spawn(async move {
            let _in_flight = in_flight;
            let _permit = sem.acquire_owned().await.unwrap();
            let handled = handler::handle_event(path.clone()).await;
            if let Handled::Unchanged { failed: true } = handled {
                mark_dirty(&dirty, "a name could not be converted");
            }
            if scan_inside {
                match handled {
                    Handled::Renamed(new) => queue.request_arrival(new, created_only),
                    // Not renamed (e.g. skipped): its contents still need a look.
                    Handled::Unchanged { .. } => queue.request_arrival(path, created_only),
                    Handled::Gone => {}
                }
            }
        });
    } else if scan_inside && std::fs::symlink_metadata(&path).is_ok() {
        queue.request_arrival(path, created_only);
    }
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
    /// Text of the config file last read, applied or not.
    seen_text: Option<String>,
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

/// Results of work done off the event loop, with the epoch they started from.
enum Background {
    /// The config file was read again.
    Reloaded(Loaded, u64),
    /// The applied config with its paths checked again on disk.
    Revalidated(Config, u64),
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
        Background::Reloaded(_, epoch) if epoch != active.epoch => {
            // Read while another config was being applied: read the file again.
            ctx.config_changed.notify_one();
        }
        Background::Reloaded(loaded, _) => {
            if loaded.text == active.seen_text {
                return;
            }
            active.seen_text = loaded.text;
            match loaded.error {
                Some(e) => warn!("Config not reloaded, keeping the current one: {}", e),
                None => {
                    apply_config(
                        active,
                        loaded.config,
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
        Background::Revalidated(_, epoch) if epoch != active.epoch => {}
        Background::Revalidated(config, _) => {
            let entries: HashSet<ActiveEntry> = config.active_entries().into_iter().collect();
            let current: HashSet<ActiveEntry> = active.entries.iter().cloned().collect();
            let protect = config.protect_rules();
            let protect_changed =
                active.protect.loses_any(&protect) || protect.loses_any(&active.protect);
            if entries != current || protect_changed {
                apply_config(active, config, ctx.queue, ctx.sink, "updated watch paths");
            }
        }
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
    queue.on_startup_done(end_startup_scan);
    for job in jobs {
        queue.request(job, Kind::Startup);
    }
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

/// Switch to `config`: update the stream if the watched folders changed, install the
/// new rules, and scan only where the rules changed.
fn apply_config(active: &mut Active, config: Config, queue: &ScanQueue, sink: &Sink, event: &str) {
    let entries = config.active_entries();
    let protect = config.protect_rules();
    let roots = watch_roots(&entries);
    let mut replay_cut = false;
    if roots != active.roots {
        let latest = active.latest_id();
        match EventStream::start(&roots, sink.clone(), None, latest) {
            Ok(stream) => {
                // Start the new stream before stopping the old one to avoid a gap.
                let old = std::mem::replace(&mut active.stream, stream);
                if active.replay.is_some() {
                    // The old stream may still hold a long history: do not wait for it.
                    if let Some(old) = old {
                        old.abandon();
                    }
                    replay_cut = true;
                } else {
                    drop(old);
                }
                active.roots = roots;
            }
            Err(e) => {
                error!("Failed to update the file system event stream: {}", e);
                mark_dirty(&active.dirty, "the event stream could not be updated");
            }
        }
    }

    let old: HashSet<&ActiveEntry> = active.entries.iter().collect();
    let new: HashSet<&ActiveEntry> = entries.iter().collect();
    let mut changed: Vec<PathBuf> = old
        .symmetric_difference(&new)
        .map(|e| e.canonical.clone())
        .collect();
    changed.sort();
    changed.dedup();
    let unprotected = active.protect.loses_any(&protect);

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
    if unprotected {
        for job in rules.startup_jobs() {
            queue.request(job, Kind::Config);
        }
    }

    log_watch_summary(event, &entries);
    active.root_inodes = with_inodes(&entries);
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
    let (_, uuid) = resume::data_volume()?;
    Some(ResumeState {
        version: env!("CARGO_PKG_VERSION").to_string(),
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
    {
        resume::discard();
        return;
    }
    let deadline = Instant::now() + resume::DRAIN_TIMEOUT;
    loop {
        let (_, rules) = h.queue.rules().snapshot();
        while let Ok(batch) = rx.try_recv() {
            let merged = merge_batch(pending, batch, &rules);
            if merged.paired || !merged.dropped.is_empty() {
                mark_dirty(&h.dirty, "events arrived while stopping");
            }
        }
        for (path, seen) in pending.drain() {
            process_path(path, seen, &rules, h);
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

pub async fn start_watcher(loaded: Loaded) {
    let (tx, mut rx) = mpsc::channel(fsevents::CHANNEL_CAPACITY);
    let sink = Sink {
        tx,
        overflow: Arc::new(AtomicBool::new(false)),
    };

    let config = loaded.config;
    let entries = config.active_entries();
    let roots = watch_roots(&entries);
    let root_inodes = with_inodes(&entries);
    let protect = config.protect_rules();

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
        version: env!("CARGO_PKG_VERSION"),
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
    spawn_heartbeat_task(heartbeat.clone(), config_changed.clone());
    spawn_binary_watchdog();

    let queue = ScanQueue::start(Arc::new(RulesCell::new(ScanRules::new(&config))));
    let mut active = Active {
        protect,
        config,
        entries,
        roots,
        stream,
        seen_text: loaded.text,
        epoch: 0,
        applied_hash: loaded.hash.clone(),
        root_inodes,
        replay: None,
        coverage_ok: false,
        last_full_scan: 0,
        dirty: Arc::new(AtomicBool::new(false)),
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
                let (_, rules) = queue.rules().snapshot();
                revalidate_now |= batch.iter().any(|e| e.has(fsevents::ROOT_CHANGED));
                let merged = merge_batch(&mut pending, batch, &rules);
                if merged.paired {
                    mark_dirty(&active.dirty, "a folder rename was not scanned");
                }
                for path in merged.dropped {
                    for job in rescan_jobs(Some(&path), &rules) {
                        queue.request(job, Kind::Rescan);
                    }
                }
            }
            _ = debounce_timer.tick() => {
                let (_, rules) = queue.rules().snapshot();
                if sink.overflow.swap(false, Ordering::AcqRel) {
                    warn!("Too many file system events at once. Rescanning watch paths.");
                    mark_dirty(&active.dirty, "file system events were dropped");
                    abort_replay(&mut active, &queue, &sink, "too many events at once", true);
                    for job in rescan_jobs(None, &rules) {
                        queue.request(job, Kind::Rescan);
                    }
                }
                for (path, seen) in pending.drain() {
                    process_path(path, seen, &rules, &handling);
                }
                check_replay(&mut active, &queue, &sink);
                if std::mem::take(&mut revalidate_now) {
                    revalidate_timer.reset_immediately();
                }
            }
            _ = config_changed.notified() => {
                let tx = bg_tx.clone();
                let epoch = active.epoch;
                tokio::task::spawn_blocking(move || {
                    let loaded = load_config_file(&CONFIG_PATH);
                    let _ = tx.blocking_send(Background::Reloaded(loaded, epoch));
                });
            }
            _ = revalidate_timer.tick() => {
                let tx = bg_tx.clone();
                let epoch = active.epoch;
                let mut config = active.config.clone();
                tokio::task::spawn_blocking(move || {
                    config.refresh_statuses();
                    let _ = tx.blocking_send(Background::Revalidated(config, epoch));
                });
            }
            Some(result) = bg_rx.recv() => {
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
                STOPPING.store(true, Ordering::Release);
                let _ = std::fs::remove_file(&*HEARTBEAT_PATH);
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
    use crate::fsevents::{CREATED, IS_DIR, MUST_SCAN_SUBDIRS, RENAMED, RawEvent};
    use nfd2nfc_core::protect::ProtectRules;

    fn ev(path: &Path, flags: u32, id: u64) -> RawEvent {
        RawEvent {
            path: path.to_path_buf(),
            flags,
            id,
            historical: false,
        }
    }

    #[test]
    fn stale_background_results_are_not_applied() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        let (tx, _rx) = mpsc::channel(8);
        let sink = Sink {
            tx,
            overflow: Arc::new(AtomicBool::new(false)),
        };
        let queue = ScanQueue::new(Arc::new(RulesCell::new(ScanRules::new(&Config::default()))));
        let heartbeat = Mutex::new(String::new());
        let config_changed = Notify::new();
        let ctx = Apply {
            queue: &queue,
            sink: &sink,
            heartbeat: &heartbeat,
            config_changed: &config_changed,
        };
        let mut active = Active {
            config: Config::default(),
            entries: Vec::new(),
            protect: ProtectRules::empty(),
            roots: Vec::new(),
            stream: None,
            seen_text: None,
            epoch: 3,
            applied_hash: String::new(),
            root_inodes: Vec::new(),
            replay: None,
            coverage_ok: false,
            last_full_scan: 0,
            dirty: Arc::new(AtomicBool::new(false)),
        };
        let mut watching = Config {
            paths: vec![config::PathEntry::new(dir.clone(), PathAction::Watch)],
            protect: Vec::new(),
        };
        watching.refresh_statuses();

        // Started before the last apply (epoch 2): ignored.
        handle_background(
            &mut active,
            Background::Revalidated(watching.clone(), 2),
            &ctx,
        );
        assert!(active.entries.is_empty());
        assert_eq!(active.epoch, 3);

        // Current: applied, and the epoch moves on.
        handle_background(&mut active, Background::Revalidated(watching, 3), &ctx);
        assert_eq!(active.entries.len(), 1);
        assert_eq!(active.epoch, 4);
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
    fn merges_flags_and_pairs_renames() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let new = root.join("new");
        std::fs::create_dir(&new).unwrap();
        let old = root.join("old");
        let outside_old = PathBuf::from("/nonexistent-elsewhere/old");
        let rules = ScanRules::from_parts(
            vec![ActiveEntry {
                canonical: root.clone(),
                action: PathAction::Watch,
            }],
            ProtectRules::empty(),
        );

        let mut pending = HashMap::new();
        let dropped = merge_batch(
            &mut pending,
            vec![
                ev(&new, CREATED, 1),
                ev(&new, IS_DIR, 2),
                ev(Path::new("/"), MUST_SCAN_SUBDIRS, 3),
            ],
            &rules,
        );
        assert_eq!(dropped.dropped, vec![PathBuf::from("/")]);
        assert!(!dropped.paired);
        assert_eq!(pending[&new].flags, CREATED | IS_DIR);
        assert!(!pending[&new].moved_within);

        // Renamed within the watched folder: no scan needed, but the run is marked.
        let mut pending = HashMap::new();
        let merged = merge_batch(
            &mut pending,
            vec![
                ev(&old, RENAMED | IS_DIR, 10),
                ev(&new, RENAMED | IS_DIR, 11),
            ],
            &rules,
        );
        assert!(pending[&new].moved_within);
        assert!(merged.paired);

        // Replayed history is never paired (its order is not reliable).
        let mut pending = HashMap::new();
        let historical = |p: &Path, id| RawEvent {
            historical: true,
            ..ev(p, RENAMED | IS_DIR, id)
        };
        let merged = merge_batch(
            &mut pending,
            vec![historical(&old, 30), historical(&new, 31)],
            &rules,
        );
        assert!(!pending[&new].moved_within);
        assert!(!merged.paired);

        // Moved in from outside (its old path is not even watched): scan.
        let mut pending = HashMap::new();
        merge_batch(
            &mut pending,
            vec![
                ev(&outside_old, RENAMED | IS_DIR, 20),
                ev(&new, RENAMED | IS_DIR, 21),
            ],
            &rules,
        );
        assert!(!pending[&new].moved_within);
    }
}
