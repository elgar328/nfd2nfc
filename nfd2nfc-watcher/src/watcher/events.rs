//! Events from the stream: merged per path over a debounce window, then converted
//! or queued for a scan. Work in flight is counted so stopping can wait for it.

use crate::fsevents::{self, Batch, name_needs_conversion};
use crate::handler::{self, Handled};
use crate::scanner::{Kind, ScanQueue, dropped_jobs, rescan_jobs};
use log::{debug, warn};
use nfd2nfc_core::config;
use nfd2nfc_core::scan::ScanRules;
use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::spawn;
use tokio::sync::Semaphore;

/// Paths with the flags their events reported, OR-merged over a debounce window.
pub(crate) type Pending = HashMap<PathBuf, u32>;

/// What `merge_batch` found besides the merged paths: places where changes may have
/// gone unreported.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Merged {
    /// Dropped-event notices.
    pub dropped: Vec<PathBuf>,
    /// Watch roots that were moved, replaced or deleted.
    pub root_changed: Vec<PathBuf>,
    /// Folders holding names left to a rescan because too many waited to be converted
    /// (see `MAX_QUEUED`).
    pub overflowed: Vec<PathBuf>,
}

impl Merged {
    pub fn is_empty(&self) -> bool {
        self.dropped.is_empty() && self.root_changed.is_empty() && self.overflowed.is_empty()
    }
}

/// Merge a batch into the pending map.
///
/// Flags of the same path are OR-ed, so a later event never hides what an earlier
/// one reported. Every folder that was renamed, created or cloned is scanned later,
/// wherever it came from.
pub(crate) fn merge_batch(pending: &mut Pending, batch: Batch) -> Merged {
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
        *pending.entry(event.path).or_default() |= event.flags;
    }
    merged
}

/// Note that this run may have missed something, so its resume point must not be
/// saved (the next start scans in full).
pub(super) fn mark_dirty(dirty: &AtomicBool, reason: &str) {
    if !dirty.swap(true, Ordering::AcqRel) {
        debug!("The next start will scan in full: {}", reason);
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
pub(super) fn spawn_counted(h: &Handling, f: impl FnOnce() + Send + 'static) {
    let in_flight = InFlight::new(h);
    tokio::task::spawn_blocking(move || {
        f();
        in_flight.done();
    });
}

/// Run `f` on the blocking pool and wait for it. The runtime's few workers also drive
/// its timers and signals (see `WORKER_THREADS` in main.rs), so a file system call that
/// hangs (a network volume that stops answering) must not hold one. A panic in `f`
/// goes on in the calling task.
pub(super) async fn off_workers<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    match tokio::task::spawn_blocking(f).await {
        Ok(value) => value,
        Err(e) => match e.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(e) => panic!("blocking work did not finish: {e}"),
        },
    }
}

/// What event handling needs besides the rules.
pub(crate) struct Handling {
    pub queue: ScanQueue,
    /// Conversions running at once (see `MAX_CONCURRENT_TASKS` in watcher.rs).
    pub semaphore: Arc<Semaphore>,
    pub in_flight: Arc<AtomicUsize>,
    pub dirty: Arc<AtomicBool>,
    pub backlog: Arc<Backlog>,
}

/// Maximum number of conversions waiting or running at once. Names beyond it are left
/// to a rescan of their folder, so a burst of new names (a large copy or extraction)
/// cannot pile up tasks without bound. A burst directly in a watch folder rescans that
/// whole watch folder (at most every 30 s, see `RESCAN_COOLDOWN`).
pub(crate) const MAX_QUEUED: usize = 10_000;

/// How often reaching `MAX_QUEUED` is logged (a burst reaches it again and again).
const BACKLOG_WARN_EVERY: Duration = Duration::from_secs(60);

/// Conversions waiting or running.
#[derive(Default)]
pub(crate) struct Backlog {
    queued: AtomicUsize,
    /// When reaching the limit was last logged.
    warned: Mutex<Option<Instant>>,
}

impl Backlog {
    /// Whether reaching the limit should be logged now.
    fn should_warn(&self) -> bool {
        let mut warned = self.warned.lock().unwrap_or_else(|e| e.into_inner());
        if warned.is_some_and(|t| t.elapsed() < BACKLOG_WARN_EVERY) {
            return false;
        }
        *warned = Some(Instant::now());
        true
    }
}

/// One queued conversion, counted until dropped.
struct Queued(Arc<Backlog>);

impl Queued {
    fn new(backlog: &Arc<Backlog>) -> Queued {
        backlog.queued.fetch_add(1, Ordering::AcqRel);
        Queued(backlog.clone())
    }
}

impl Drop for Queued {
    fn drop(&mut self) {
        self.0.queued.fetch_sub(1, Ordering::AcqRel);
    }
}

/// What to do after handling one path off the event loop.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Next {
    Nothing,
    /// Check whether a folder arrived (it touches the disk).
    Arrival(ArrivalCheck),
    /// Rescan this folder: too many conversions are queued.
    Rescan(PathBuf),
}

/// Handle the merged events of every pending path, then queue the disk work they
/// need off the event loop.
pub(super) fn handle_pending(pending: &mut Pending, rules: &ScanRules, h: &Handling) {
    let mut checks = Vec::new();
    let mut rescans = HashSet::new();
    for (path, flags) in pending.drain() {
        match process_path(path, flags, rules, h) {
            Next::Nothing => {}
            Next::Arrival(check) => checks.push(check),
            Next::Rescan(dir) => {
                rescans.insert(dir);
            }
        }
    }
    spawn_arrival_checks(checks, h);
    if !rescans.is_empty() {
        if h.backlog.should_warn() {
            warn!(
                "More than {} names to convert at once; rescanning their folders instead.",
                MAX_QUEUED
            );
        }
        let merged = Merged {
            overflowed: rescans.into_iter().collect(),
            ..Merged::default()
        };
        spawn_rescans(merged, h);
    }
}

/// A folder that may have arrived, to be checked off the event loop:
/// (path, reported as created only).
type ArrivalCheck = (PathBuf, bool);

/// Handle the merged events of one path: start its conversion, or say what disk work
/// is left (the caller batches it off the event loop).
#[must_use]
fn process_path(path: PathBuf, flags: u32, rules: &ScanRules, h: &Handling) -> Next {
    let queue = &h.queue;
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
        if h.backlog.queued.load(Ordering::Acquire) >= MAX_QUEUED {
            // A folder that arrived is scanned anyway, which converts its own name too.
            return match (scan_inside, path.parent()) {
                (true, _) => Next::Rescan(path),
                (false, Some(parent)) => Next::Rescan(parent.to_path_buf()),
                (false, None) => Next::Nothing,
            };
        }
        let queued = Queued::new(&h.backlog);
        let sem = h.semaphore.clone();
        let queue = queue.clone();
        let dirty = h.dirty.clone();
        let in_flight = InFlight::new(h);
        spawn(async move {
            // Held until this task ends, after the blocking call below returned.
            let _permit = sem.acquire_owned().await.unwrap();
            // One blocking call per conversion, so a conversion keeps one blocking
            // thread busy (see `MAX_CONCURRENT_TASKS`). A panic in a later step leaves
            // `in_flight` unfinished, which marks the run dirty.
            let _ = tokio::task::spawn_blocking(move || {
                // The rules are checked again right before renaming: they may have
                // changed while this task waited. A panic (logged by the panic hook)
                // counts as a failed conversion, so the steps below still run.
                let handled = catch_unwind(AssertUnwindSafe(|| {
                    handler::handle_event(&path, queue.rules())
                }))
                .unwrap_or(Handled::Unchanged { failed: true });
                if let Handled::Unchanged { failed: true } = handled {
                    mark_dirty(&dirty, "a name could not be converted");
                }
                if scan_inside {
                    let arrived = match handled {
                        Handled::Renamed(new) => Some(new),
                        // Not renamed (e.g. skipped): its contents still need a look.
                        Handled::Unchanged { .. } => Some(path),
                        Handled::Gone => None,
                    };
                    if let Some(dir) = arrived {
                        queue.request_arrival(dir, created_only);
                    }
                }
                drop(queued);
                in_flight.done();
            })
            .await;
        });
        Next::Nothing
    } else if scan_inside {
        Next::Arrival((path, created_only))
    } else {
        Next::Nothing
    }
}

/// Queue arrival scans off the event loop (`request_arrival` checks that each is
/// still a folder).
fn spawn_arrival_checks(checks: Vec<ArrivalCheck>, h: &Handling) {
    if checks.is_empty() {
        return;
    }
    let queue = h.queue.clone();
    spawn_counted(h, move || {
        for (path, created_only) in checks {
            queue.request_arrival(path, created_only);
        }
    });
}

/// Queue rescans for places where changes may have gone unreported, off the event
/// loop (finding the jobs looks at the disk).
pub(super) fn spawn_rescans(merged: Merged, h: &Handling) {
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
                    .chain(&merged.overflowed)
                    .flat_map(|p| rescan_jobs(Some(p), &rules)),
            );
        queue.request_all(jobs, Kind::Rescan);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn work_off_the_workers_gives_its_value_or_its_panic() {
        assert_eq!(off_workers(|| 1 + 1).await, 2);
        let failed = tokio::spawn(off_workers(|| -> u8 { panic!("boom") }))
            .await
            .unwrap_err();
        assert!(failed.is_panic());
        let panic = failed.into_panic();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"boom"));
    }
    use crate::fsevents::{CREATED, IS_DIR, MUST_SCAN_SUBDIRS, RENAMED, ROOT_CHANGED, RawEvent};
    use nfd2nfc_core::config::Config;
    use nfd2nfc_core::scan::RulesCell;
    use std::path::Path;

    fn ev(path: &Path, flags: u32, id: u64) -> RawEvent {
        RawEvent {
            path: path.to_path_buf(),
            flags,
            id,
        }
    }

    fn test_handling() -> Handling {
        Handling {
            queue: ScanQueue::new(Arc::new(RulesCell::new(ScanRules::new(&Config::default())))),
            semaphore: Arc::new(Semaphore::new(1)),
            in_flight: Arc::new(AtomicUsize::new(0)),
            dirty: Arc::new(AtomicBool::new(false)),
            backlog: Arc::new(Backlog::default()),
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

    fn watching(dir: &Path) -> Handling {
        let entry = nfd2nfc_core::config::ActiveEntry {
            canonical: dir.to_path_buf(),
            action: nfd2nfc_core::config::PathAction::Watch,
            dev: 0,
        };
        let rules =
            ScanRules::from_parts(vec![entry], nfd2nfc_core::protect::ProtectRules::empty());
        Handling {
            queue: ScanQueue::new(Arc::new(RulesCell::new(rules))),
            ..test_handling()
        }
    }

    #[test]
    fn a_full_backlog_turns_names_into_folder_rescans() {
        let h = watching(Path::new("/w"));
        let (_, rules) = h.queue.rules().snapshot();
        h.backlog.queued.store(MAX_QUEUED, Ordering::Release);
        let nfd = "\u{1100}\u{1161}";
        let file = PathBuf::from(format!("/w/a/{nfd}.txt"));
        assert_eq!(
            process_path(file, CREATED, &rules, &h),
            Next::Rescan(PathBuf::from("/w/a"))
        );
        // A folder that arrived is rescanned itself (its scan converts its name).
        let dir = PathBuf::from(format!("/w/a/{nfd}"));
        assert_eq!(
            process_path(dir.clone(), CREATED | IS_DIR, &rules, &h),
            Next::Rescan(dir)
        );
        // Logged once for a while.
        assert!(h.backlog.should_warn());
        assert!(!h.backlog.should_warn());
        // Nothing was queued meanwhile.
        assert_eq!(h.backlog.queued.load(Ordering::Acquire), MAX_QUEUED);
        assert_eq!(h.in_flight.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn a_queued_conversion_is_counted_until_it_ends() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        let h = watching(&dir);
        let (_, rules) = h.queue.rules().snapshot();
        // A name that is gone by the time the task looks.
        let file = dir.join("\u{1100}\u{1161}.txt");
        assert_eq!(process_path(file, CREATED, &rules, &h), Next::Nothing);
        assert_eq!(h.backlog.queued.load(Ordering::Acquire), 1);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        // Counted as queued no longer than as in flight.
        while h.in_flight.load(Ordering::Acquire) > 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(h.backlog.queued.load(Ordering::Acquire), 0);
        assert!(!h.dirty.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn conversions_give_back_their_permit() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        // One permit: the second conversion runs only once the first gave it back.
        let h = watching(&dir);
        let (_, rules) = h.queue.rules().snapshot();
        for name in ["\u{1100}\u{1161}.txt", "\u{1102}\u{1161}.txt"] {
            assert_eq!(
                process_path(dir.join(name), CREATED, &rules, &h),
                Next::Nothing
            );
        }
        assert_eq!(h.in_flight.load(Ordering::Acquire), 2);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while h.in_flight.load(Ordering::Acquire) > 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(h.in_flight.load(Ordering::Acquire), 0);
        assert_eq!(h.backlog.queued.load(Ordering::Acquire), 0);
        assert!(!h.dirty.load(Ordering::Acquire));
        // Given back when the task ends, right after its count dropped.
        let permit = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            h.semaphore.clone().acquire_owned(),
        )
        .await;
        assert!(permit.is_ok_and(|p| p.is_ok()));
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
        assert_eq!(pending[&new], CREATED | IS_DIR | RENAMED);
        // Both halves of a rename are kept; the new path gets its scan.
        assert_eq!(pending[&old], RENAMED | IS_DIR);
    }
}
