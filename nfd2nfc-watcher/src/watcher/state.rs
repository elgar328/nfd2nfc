//! The config the watcher works with: loading and applying it, keeping the event
//! stream on the watched folders, the history replay and the full startup scan.

use super::access;
use super::events::mark_dirty;
use super::heartbeat::set_stream_down;
use crate::fsevents::{EventStream, Root, Sink};
use crate::resume;
use crate::scanner::{Kind, ScanQueue, rescan_jobs};
use log::{debug, error, info, warn};
use nfd2nfc_core::config::{self, ActiveEntry, Config, PathAction};
use nfd2nfc_core::constants::HEARTBEAT_PATH;
use nfd2nfc_core::protect::ProtectRules;
use nfd2nfc_core::scan::{ScanJob, ScanRules};
use nfd2nfc_core::utils::{CONFIG_HASH_INVALID, CONFIG_HASH_NONE, config_hash};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tokio::sync::Notify;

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
/// protected location, or one on a volume mounted inside it) gets no root of its own,
/// because the outer one already delivers its events (also those of an inner volume,
/// verified 2026-12-02); it still takes part in event filtering.
pub(super) fn watch_roots(entries: &[ActiveEntry]) -> Vec<Root> {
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
pub(super) fn log_watch_summary(event: &str, entries: &[ActiveEntry]) {
    let count = |a: PathAction| entries.iter().filter(|e| e.action == a).count();
    if entries.is_empty() {
        info!(
            "nfd2nfc-watcher v{} {}; no paths configured",
            env!("CARGO_PKG_VERSION"),
            event
        );
    } else {
        info!(
            "nfd2nfc-watcher v{} {}; paths: {} watch, {} top-level, {} excluded",
            env!("CARGO_PKG_VERSION"),
            event,
            count(PathAction::Watch),
            count(PathAction::WatchTopLevel),
            count(PathAction::Exclude)
        );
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

/// Zero removes the file (read back as zero), so a clean stop or an uninstall leaves
/// no marker behind.
fn write_unfinished_starts(n: u32) {
    if n == 0 {
        let _ = std::fs::remove_file(startup_marker_path());
    } else {
        let _ = std::fs::write(startup_marker_path(), n.to_string());
    }
}

/// Whether to run the startup scan. After two starts in a row that ended without
/// finishing it (likely crashes during the scan), one start skips it.
fn begin_startup_scan() -> bool {
    let n = read_unfinished_starts();
    if n >= 2 {
        warn!(
            "Skipping the startup scan: the last {} starts ended before it finished",
            n
        );
        write_unfinished_starts(0);
        return false;
    }
    write_unfinished_starts(n + 1);
    true
}

pub(super) fn end_startup_scan() {
    write_unfinished_starts(0);
}

/// A config read from disk.
pub(crate) struct Loaded {
    pub config: Config,
    /// The file text (`None` when there is no file).
    pub text: Option<String>,
    /// Hash published in the heartbeat when this config is applied.
    pub hash: String,
    /// Why the file could not be used, on one line for the log (`ConfigError::describe`).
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
            error: Some(config::ConfigError::Io(e).describe()),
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
                error: Some(e.describe()),
            },
        },
    }
}

/// A history replay in progress (the start resumes from the last run).
pub(super) struct Replay {
    pub(super) started: Instant,
}

/// The config the watcher works with, and the event stream for its paths.
pub(super) struct Active {
    pub(super) config: Config,
    pub(super) entries: Vec<ActiveEntry>,
    pub(super) protect: ProtectRules,
    pub(super) roots: Vec<Root>,
    pub(super) stream: Option<EventStream>,
    /// Text and hash of the config file last read, applied or not. The hash tells a
    /// read error (`CONFIG_HASH_INVALID`) from a missing file (`CONFIG_HASH_NONE`),
    /// which both have no text.
    pub(super) seen: (Option<String>, String),
    /// Bumped whenever a config is applied. Background results carry the epoch they
    /// started from, so a result computed from an older state is never applied over
    /// a newer one.
    pub(super) epoch: u64,
    /// Hash of the applied config text (as published in the heartbeat).
    pub(super) applied_hash: String,
    /// Applied entries with the inode of their folder when they were applied.
    pub(super) root_inodes: Vec<(ActiveEntry, u64)>,
    pub(super) replay: Option<Replay>,
    /// Every watched folder was covered this run: by a full startup scan, or by the
    /// replayed history.
    pub(super) coverage_ok: bool,
    /// When the last full startup scan was requested (unix seconds).
    pub(super) last_full_scan: u64,
    /// Something may have been missed this run (see `mark_dirty`).
    pub(super) dirty: Arc<AtomicBool>,
    /// The last attempt to point the stream at the watched folders failed.
    pub(super) stream_failed: bool,
    /// Config reads started so far; numbers them (see `Background::Reloaded`).
    pub(super) reads_issued: u64,
    /// Number of the newest config read handled.
    pub(super) newest_read: u64,
}

impl Active {
    /// Number a config read about to start.
    pub(super) fn next_read(&mut self) -> u64 {
        self.reads_issued += 1;
        self.reads_issued
    }

    /// The resume point of the current stream.
    pub(super) fn latest_id(&self) -> u64 {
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
pub(super) enum Background {
    /// The config file was read again. Reads may finish out of order, and one older
    /// than a read already handled holds older text: `read` numbers them.
    Reloaded {
        loaded: Loaded,
        inodes: RootInodes,
        epoch: u64,
        read: u64,
    },
    /// The applied config with its paths checked again on disk.
    Revalidated {
        config: Config,
        inodes: RootInodes,
        epoch: u64,
    },
}

/// Shared handles the background results are applied with.
pub(super) struct Apply<'a> {
    pub(super) queue: &'a ScanQueue,
    pub(super) sink: &'a Sink,
    /// Hash of the applied config, published by the heartbeat.
    pub(super) heartbeat: &'a Mutex<String>,
    pub(super) config_changed: &'a Notify,
}

pub(super) fn handle_background(active: &mut Active, result: Background, ctx: &Apply) {
    match result {
        Background::Reloaded { read, .. } if read <= active.newest_read => {}
        Background::Reloaded { epoch, read, .. } if epoch != active.epoch => {
            active.newest_read = read;
            // Read while another config was being applied: read the file again.
            ctx.config_changed.notify_one();
        }
        Background::Reloaded {
            loaded,
            inodes,
            read,
            ..
        } => {
            active.newest_read = read;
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
                    *ctx.heartbeat.lock().unwrap_or_else(|e| e.into_inner()) = loaded.hash.clone();
                }
            }
        }
        // Checked against a config that has been replaced since: drop it.
        Background::Revalidated { epoch, .. } if epoch != active.epoch => {}
        Background::Revalidated { config, inodes, .. } => {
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
pub(super) fn start_full_scan(active: &mut Active, queue: &ScanQueue) {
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
pub(super) fn abort_replay(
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
        "Not using the change history ({}); scanning watch paths...",
        reason
    );
    mark_dirty(&active.dirty, "the history replay did not finish");
    if restart_stream {
        let latest = active.latest_id();
        let started = {
            let _wait = access::begin(None, true);
            EventStream::start(&active.roots, sink.clone(), None, latest)
        };
        match started {
            Ok(stream) => {
                if let Some(old) = std::mem::replace(&mut active.stream, stream) {
                    old.abandon();
                }
            }
            Err(e) => {
                error!(
                    "Failed to restart the file system event stream: {}; not watching, retrying...",
                    e
                );
                // The old stream would go on replaying the history given up on.
                stream_down(active, "the event stream could not be restarted");
            }
        }
    }
    start_full_scan(active, queue);
}

/// No working event stream: nothing is watched until `retry_stream` starts one, which
/// rescans every root it then watches. The heartbeat says so, and the run cannot be
/// resumed from (changes meanwhile are not reported).
pub(super) fn stream_down(active: &mut Active, reason: &str) {
    if let Some(old) = active.stream.take() {
        old.abandon();
    }
    active.roots.clear();
    active.stream_failed = true;
    mark_dirty(&active.dirty, reason);
    set_stream_down(true);
}

/// Rescan each of `roots` that is not among the `watched` ones.
fn rescan_unwatched_roots(roots: &[Root], watched: &[Root], queue: &ScanQueue) {
    for root in roots.iter().filter(|r| !watched.contains(r)) {
        let job = if root.recursive {
            ScanJob::Tree(root.path.clone())
        } else {
            ScanJob::Children(root.path.clone())
        };
        queue.request(job, Kind::Rescan);
    }
}

/// Point the event stream at `roots`. Returns `None` if the new stream could not be
/// started (the old one keeps running; without one the watcher shows as not watching,
/// see `stream_down`), else whether a history replay was cut short (the caller then
/// aborts it).
///
/// The new stream starts before the old one stops and picks up where FSEvents is now
/// (see `EventStream::start_replacement`). The old one is flushed and stopped before
/// this returns, so none of its events arrive later; until then they may come between
/// the new stream's, which does no harm (events are merged per path, and each is
/// checked against the disk). Only during a replay is the old stream abandoned
/// instead, since it may still hold a long history; the replay is then given up.
///
/// After a failure (no stream, or one on older folders), the folders watched only now
/// are rescanned, whoever calls: changes made there while they were not watched were
/// never reported.
fn replace_stream(
    active: &mut Active,
    roots: Vec<Root>,
    sink: &Sink,
    queue: &ScanQueue,
) -> Option<bool> {
    // New folders were opened beforehand (`access::probe`); should creating the stream
    // still wait for one, the heartbeat goes on and shows it.
    let started = {
        let _wait = access::begin(None, true);
        EventStream::start_replacement(&roots, sink.clone())
    };
    match started {
        Ok(stream) => {
            let old = std::mem::replace(&mut active.stream, stream);
            let mut replay_cut = false;
            if active.replay.is_some() {
                if let Some(old) = old {
                    old.abandon();
                }
                replay_cut = true;
            } else {
                // Its wrap notice may come while it is flushed, and the stream is gone
                // before the next `check_ids_wrapped`.
                let progress = old.as_ref().map(|o| o.progress().clone());
                drop(old);
                if progress.is_some_and(|p| p.take_wrap()) {
                    rescan_after_wrap(active, queue);
                }
            }
            // Not said when no paths are left to watch (the config summary says so).
            if std::mem::take(&mut active.stream_failed) && !roots.is_empty() {
                info!("The file system event stream watches the configured paths again");
                rescan_unwatched_roots(&roots, &active.roots, queue);
            }
            active.roots = roots;
            set_stream_down(false);
            Some(replay_cut)
        }
        Err(e) => {
            let first = !std::mem::replace(&mut active.stream_failed, true);
            if active.stream.is_none() {
                // Nothing is watched (no paths before, or the stream was down): shown as
                // not watching, like after `stream_down` (the roots are already empty).
                if first {
                    error!(
                        "Failed to start the file system event stream: {}; not watching, retrying...",
                        e
                    );
                }
                set_stream_down(true);
            } else if first {
                error!(
                    "Failed to update the file system event stream: {}; retrying...",
                    e
                );
            }
            mark_dirty(&active.dirty, "the event stream could not be updated");
            None
        }
    }
}

/// Whether the stream already watches `roots`. After a failure, a match means the
/// stream covers the applied paths after all (they changed back, or there are none:
/// without a stream no roots are kept), so the failure is cleared and nothing is
/// left to retry.
fn stream_matches(active: &mut Active, roots: &[Root]) -> bool {
    if roots != active.roots {
        return false;
    }
    if std::mem::take(&mut active.stream_failed) {
        set_stream_down(false);
    }
    true
}

/// After a failed stream update, try again to watch the applied paths. Folders that
/// get watched only now are rescanned (see `replace_stream`).
pub(super) fn retry_stream(active: &mut Active, queue: &ScanQueue, sink: &Sink) {
    if !active.stream_failed {
        return;
    }
    let roots = watch_roots(&active.entries);
    if stream_matches(active, &roots) {
        return;
    }
    let Some(replay_cut) = replace_stream(active, roots, sink, queue) else {
        return;
    };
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
    if !stream_matches(active, &roots) {
        replay_cut = replace_stream(active, roots, sink, queue).unwrap_or(false);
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
    let mut jobs = Vec::new();
    for dir in &changed {
        jobs.push(ScanJob::Tree(dir.clone()));
        jobs.push(ScanJob::Name(dir.clone()));
        // Folders on the way were kept as they were while they held an entry.
        jobs.extend(
            ancestors_below_root(dir, &rules)
                .into_iter()
                .map(ScanJob::Name),
        );
    }
    if unprotected_names {
        jobs.extend(rules.startup_jobs());
    } else {
        for dir in unprotected_paths {
            jobs.push(ScanJob::Tree(dir.clone()));
            jobs.push(ScanJob::Name(dir));
        }
    }
    queue.request_all(jobs, Kind::Config);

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

/// Event ids wrapped around outside a replay (a replay is given up instead, see
/// `check_replay`): events around the wrap may be lost, so the run cannot be resumed
/// from and every watch path is rescanned. Once per stream.
pub(super) fn check_ids_wrapped(active: &Active, queue: &ScanQueue) {
    if active.replay.is_some() {
        return;
    }
    let Some(stream) = &active.stream else {
        return;
    };
    if stream.progress().take_wrap() {
        rescan_after_wrap(active, queue);
    }
}

/// Event ids wrapped around: mark the run dirty and rescan every watch path.
fn rescan_after_wrap(active: &Active, queue: &ScanQueue) {
    warn!("File system event ids wrapped around; rescanning watch paths...");
    mark_dirty(&active.dirty, "event ids wrapped around");
    let (_, rules) = queue.rules().snapshot();
    for job in rescan_jobs(None, &rules) {
        queue.request(job, Kind::Rescan);
    }
}

/// Check the replay on each housekeeping run: finished, or time to give up.
pub(super) fn check_replay(active: &mut Active, queue: &ScanQueue, sink: &Sink) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsevents::Sink;
    use nfd2nfc_core::config::ActiveEntry;
    use nfd2nfc_core::protect::ProtectRules;
    use nfd2nfc_core::scan::{RulesCell, with_inodes};
    use nfd2nfc_core::utils::{CONFIG_HASH_INVALID, CONFIG_HASH_NONE};
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use tokio::sync::{Notify, mpsc};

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
            reads_issued: 0,
            newest_read: 0,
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
            Background::Revalidated {
                config: watching.clone(),
                inodes: Vec::new(),
                epoch: 2,
            },
            &ctx,
        );
        assert!(active.entries.is_empty());
        assert_eq!(active.epoch, 3);

        // Current: applied, and the epoch moves on.
        handle_background(
            &mut active,
            Background::Revalidated {
                config: watching,
                inodes: Vec::new(),
                epoch: 3,
            },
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
    fn a_stream_that_went_down_is_started_again_and_its_roots_rescanned() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        let sink = test_sink();
        let config = config_of(&[(dir.as_path(), PathAction::Watch)], &[]);
        let mut active = empty_active(0);
        jobs_after_apply(&mut active, config.clone(), &sink);
        assert!(active.stream.is_some());

        stream_down(&mut active, "test");
        assert!(active.stream.is_none());
        assert!(active.roots.is_empty());
        assert!(active.stream_failed);
        assert!(active.dirty.load(Ordering::Acquire));

        let queue = ScanQueue::new(Arc::new(RulesCell::new(ScanRules::new(&config))));
        retry_stream(&mut active, &queue, &sink);
        assert!(active.stream.is_some());
        assert!(!active.stream_failed);
        assert_eq!(active.roots, watch_roots(&active.entries));
        assert_eq!(
            queue.pending_jobs(),
            vec![format!("{:?}", ScanJob::Tree(dir.clone()))]
        );
    }

    #[test]
    fn a_config_change_that_brings_the_stream_back_rescans_what_was_unwatched() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        let (a, b) = (dir.join("a"), dir.join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        let sink = test_sink();
        let only_a = config_of(&[(a.as_path(), PathAction::Watch)], &[]);
        let both = config_of(
            &[
                (a.as_path(), PathAction::Watch),
                (b.as_path(), PathAction::Watch),
            ],
            &[],
        );
        let tree_a = format!("{:?}", ScanJob::Tree(a.clone()));
        let tree_b = format!("{:?}", ScanJob::Tree(b.clone()));

        // A normal change rescans only the new entry.
        let mut active = empty_active(0);
        jobs_after_apply(&mut active, only_a.clone(), &sink);
        let jobs = jobs_after_apply(&mut active, both.clone(), &sink);
        assert!(jobs.contains(&tree_b), "{jobs:?}");
        assert!(!jobs.contains(&tree_a), "{jobs:?}");

        // The stream went down, then the config changed before the retry: the folder
        // that was not watched meanwhile is rescanned too.
        let mut active = empty_active(0);
        jobs_after_apply(&mut active, only_a, &sink);
        stream_down(&mut active, "test");
        let jobs = jobs_after_apply(&mut active, both, &sink);
        assert!(jobs.contains(&tree_a), "{jobs:?}");
        assert!(jobs.contains(&tree_b), "{jobs:?}");
        assert!(!active.stream_failed);
        assert!(active.stream.is_some());
    }

    #[test]
    fn wrapped_ids_outside_a_replay_rescan_once() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        let sink = test_sink();
        let config = config_of(&[(dir.as_path(), PathAction::Watch)], &[]);
        let mut active = empty_active(0);
        jobs_after_apply(&mut active, config.clone(), &sink);
        let new_queue = || ScanQueue::new(Arc::new(RulesCell::new(ScanRules::new(&config))));
        let wrap = |active: &Active| {
            let progress = active.stream.as_ref().unwrap().progress();
            progress.ids_wrapped.store(true, Ordering::Release);
        };

        // During a replay, `check_replay` deals with it.
        active.replay = Some(Replay {
            started: Instant::now(),
        });
        wrap(&active);
        let queue = new_queue();
        check_ids_wrapped(&active, &queue);
        assert!(queue.pending_jobs().is_empty());
        assert!(!active.dirty.load(Ordering::Acquire));

        active.replay = None;
        let queue = new_queue();
        check_ids_wrapped(&active, &queue);
        assert!(active.dirty.load(Ordering::Acquire));
        assert_eq!(
            queue.pending_jobs(),
            vec![format!("{:?}", ScanJob::Tree(dir.clone()))]
        );
        // Once per stream.
        let queue = new_queue();
        check_ids_wrapped(&active, &queue);
        assert!(queue.pending_jobs().is_empty());
    }

    #[test]
    fn a_wrap_on_a_replaced_stream_is_not_lost() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        let (a, b) = (dir.join("a"), dir.join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        let sink = test_sink();
        let mut active = empty_active(0);
        jobs_after_apply(
            &mut active,
            config_of(&[(a.as_path(), PathAction::Watch)], &[]),
            &sink,
        );
        let progress = active.stream.as_ref().unwrap().progress().clone();
        progress.ids_wrapped.store(true, Ordering::Release);
        // Another folder: the stream is replaced before housekeeping sees the wrap.
        let both = config_of(
            &[
                (a.as_path(), PathAction::Watch),
                (b.as_path(), PathAction::Watch),
            ],
            &[],
        );
        let jobs = jobs_after_apply(&mut active, both, &sink);
        assert!(active.dirty.load(Ordering::Acquire));
        assert!(
            jobs.contains(&format!("{:?}", ScanJob::Tree(a.clone()))),
            "{jobs:?}"
        );
        assert!(!progress.take_wrap());
    }

    #[test]
    fn removing_every_path_while_the_stream_is_down_ends_it_at_once() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        let sink = test_sink();
        let mut active = empty_active(0);
        jobs_after_apply(
            &mut active,
            config_of(&[(dir.as_path(), PathAction::Watch)], &[]),
            &sink,
        );
        stream_down(&mut active, "test");
        assert!(active.stream_failed);
        jobs_after_apply(&mut active, Config::default(), &sink);
        assert!(!active.stream_failed);
        assert!(active.stream.is_none());
    }

    #[test]
    fn a_stream_down_with_nothing_to_watch_is_not_down() {
        let sink = test_sink();
        let mut active = empty_active(0);
        stream_down(&mut active, "test");
        let queue = ScanQueue::new(Arc::new(RulesCell::new(ScanRules::new(&Config::default()))));
        retry_stream(&mut active, &queue, &sink);
        assert!(!active.stream_failed);
        assert!(queue.pending_jobs().is_empty());
    }

    #[test]
    fn a_first_stream_that_cannot_start_is_down_until_a_retry_starts_one() {
        use crate::watcher::heartbeat::SHOWN_DOWN;
        use std::os::unix::ffi::OsStrExt;
        let temp = tempfile::TempDir::new().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        let sink = test_sink();
        let config = config_of(&[(dir.as_path(), PathAction::Watch)], &[]);
        let queue = ScanQueue::new(Arc::new(RulesCell::new(ScanRules::new(&config))));
        let mut active = empty_active(0);
        // A path with a NUL byte is skipped, so the stream has nothing to watch and
        // cannot be started.
        let unwatchable = vec![Root {
            path: PathBuf::from(std::ffi::OsStr::from_bytes(b"/nul\0path")),
            recursive: true,
        }];
        assert_eq!(
            replace_stream(&mut active, unwatchable, &sink, &queue),
            None
        );
        assert!(active.stream.is_none());
        assert!(active.roots.is_empty());
        assert!(active.stream_failed);
        assert!(active.dirty.load(Ordering::Acquire));
        assert!(SHOWN_DOWN.get());

        active.entries = config.active_entries();
        retry_stream(&mut active, &queue, &sink);
        assert!(active.stream.is_some());
        assert!(!active.stream_failed);
        assert!(!SHOWN_DOWN.get());
        assert_eq!(
            queue.pending_jobs(),
            vec![format!("{:?}", ScanJob::Tree(dir.clone()))]
        );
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
            Background::Revalidated {
                config: config.clone(),
                inodes: inodes.clone(),
                epoch,
            },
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
            Background::Revalidated {
                config,
                inodes,
                epoch,
            },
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
            Background::Reloaded {
                loaded: unreadable,
                inodes: Vec::new(),
                epoch,
                read: 1,
            },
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
            Background::Reloaded {
                loaded: missing,
                inodes: Vec::new(),
                epoch,
                read: 2,
            },
            &ctx,
        );
        assert!(active.entries.is_empty());
        assert_eq!(active.applied_hash, CONFIG_HASH_NONE);
    }

    #[test]
    fn an_older_config_read_never_replaces_a_newer_one() {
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
        let read = |config: Config, text: &str| Loaded {
            config,
            text: Some(text.to_string()),
            hash: config_hash(text),
            error: None,
        };
        // Read 2 (the file as it is now) finishes first and is applied.
        let watching = config_of(&[(dir.as_path(), PathAction::Watch)], &[]);
        handle_background(
            &mut active,
            Background::Reloaded {
                loaded: read(watching, "now"),
                inodes: Vec::new(),
                epoch: 0,
                read: 2,
            },
            &ctx,
        );
        assert_eq!(active.entries.len(), 1);
        // Read 1 (an older version of the file) finishes later: dropped, even though no
        // config was applied in between that would change the epoch.
        let epoch = active.epoch;
        handle_background(
            &mut active,
            Background::Reloaded {
                loaded: read(Config::default(), "before"),
                inodes: Vec::new(),
                epoch,
                read: 1,
            },
            &ctx,
        );
        assert_eq!(active.entries.len(), 1);
        assert_eq!(active.applied_hash, config_hash("now"));
    }

    #[test]
    fn ancestors_up_to_the_governing_watch_folder() {
        let rules = ScanRules::from_parts(
            vec![ActiveEntry {
                canonical: PathBuf::from("/w"),
                action: PathAction::Watch,
                dev: 0,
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
    fn config_errors_are_one_line() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("config.toml");
        std::fs::write(&path, "config_version = 3\n\n[[paths]]\npath = /Users/me\n").unwrap();
        let error = load_config_file(&path).error.unwrap();
        assert!(!error.contains('\n'), "{error}");
        assert!(error.contains("line 4, column 8"), "{error}");

        // A folder in place of the file cannot be read.
        let error = load_config_file(temp.path()).error.unwrap();
        assert!(!error.contains('\n'), "{error}");
        assert!(error.starts_with("Failed to read config file ("), "{error}");
    }
}
