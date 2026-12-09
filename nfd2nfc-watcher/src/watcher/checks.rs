//! Disk checks that come before queuing a scan: whether a folder that arrived is still
//! there, and where to rescan after missed events or a changed watch root. They run
//! off the event loop, one blocking task per watch volume at a time: a volume that
//! stops answering (a network share) holds only its own task, and checks made for it
//! meanwhile wait in its list instead of each taking another thread.

use super::events::{Handling, InFlight, mark_dirty};
use crate::scanner::{Kind, ScanQueue, dropped_jobs, rescan_jobs};
use log::warn;
use nfd2nfc_core::config::ActiveEntry;
use nfd2nfc_core::scan::ScanRules;
use nfd2nfc_core::utils::abbreviate_home_path;
use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Arrivals and rescans waiting per volume. Beyond it a check is replaced by a rescan
/// of its watch folder, so a volume whose task does not finish cannot grow its list
/// without bound.
pub(crate) const MAX_WAITING: usize = 10_000;

/// How often reaching `MAX_WAITING` is logged.
const FALLING_BEHIND_WARN_EVERY: Duration = Duration::from_secs(60);

/// One check to run off the event loop.
#[derive(Debug)]
pub(crate) enum Check {
    /// A folder that may have arrived: (path, reported as created only).
    Arrival(PathBuf, bool),
    /// A dropped-event notice (see `dropped_jobs`).
    Dropped(PathBuf),
    /// A folder to rescan: a changed watch root, or one holding names left to a rescan
    /// (see `rescan_jobs`).
    Rescan(PathBuf),
}

/// Checks waiting for one volume's task.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Work {
    /// Reported as created only, AND-merged: false (always scan) wins.
    arrivals: HashMap<PathBuf, bool>,
    /// Never capped: notices are few, and their breadth must not shrink.
    dropped: BTreeSet<PathBuf>,
    rescans: BTreeSet<PathBuf>,
}

impl Work {
    fn is_empty(&self) -> bool {
        self.arrivals.is_empty() && self.dropped.is_empty() && self.rescans.is_empty()
    }

    /// What counts toward `MAX_WAITING`.
    fn waiting(&self) -> usize {
        self.arrivals.len() + self.rescans.len()
    }
}

/// Runs one round of checks (`run_checks`; tests put their own in).
type Runner = Arc<dyn Fn(&ScanQueue, Work) + Send + Sync>;

/// The device of the deepest entry holding a check's path, of any action, so a share
/// excluded inside a watch folder gets a task of its own; `None` for paths outside
/// every entry (dropped notices at or above them).
type Key = Option<u64>;

pub(crate) struct FolderChecks {
    /// Waiting checks per volume. A key is present while its task runs, so adding
    /// checks, taking them and ending the task all happen under this one lock.
    slots: Mutex<HashMap<Key, Work>>,
    run: Runner,
    /// When reaching `MAX_WAITING` was last logged.
    warned: Mutex<Option<Instant>>,
}

impl FolderChecks {
    pub fn new() -> FolderChecks {
        FolderChecks::with_runner(Arc::new(run_checks))
    }

    fn with_runner(run: Runner) -> FolderChecks {
        FolderChecks {
            slots: Mutex::new(HashMap::new()),
            run,
            warned: Mutex::new(None),
        }
    }

    fn slots(&self) -> MutexGuard<'_, HashMap<Key, Work>> {
        self.slots.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether reaching the limit should be logged now.
    fn should_warn(&self) -> bool {
        let mut warned = self.warned.lock().unwrap_or_else(|e| e.into_inner());
        if warned.is_some_and(|t| t.elapsed() < FALLING_BEHIND_WARN_EVERY) {
            return false;
        }
        *warned = Some(Instant::now());
        true
    }

    /// Queue checks, each in the list of its volume, and start that volume's task
    /// unless it runs. The task counts as in flight from here until its list is empty,
    /// so a waiting check keeps the resume point from being saved.
    pub fn submit(
        self: &Arc<Self>,
        h: &Handling,
        rules: &ScanRules,
        checks: impl IntoIterator<Item = Check>,
    ) {
        let mut started = Vec::new();
        let mut folded = None;
        {
            let mut slots = self.slots();
            for check in checks {
                let path = match &check {
                    Check::Arrival(p, _) | Check::Dropped(p) | Check::Rescan(p) => p,
                };
                let key = entry_for(path, rules, |_| true).map(|e| e.dev);
                let entry = entry_for(path, rules, |e| e.action.is_watch());
                let work = match slots.entry(key) {
                    Entry::Occupied(o) => o.into_mut(),
                    Entry::Vacant(v) => {
                        started.push((key, InFlight::new(h)));
                        v.insert(Work::default())
                    }
                };
                if let Some(root) = add(work, check, entry) {
                    folded = Some(root);
                }
            }
        }
        if let Some(root) = folded
            && self.should_warn()
        {
            warn!(
                "Folder checks are falling behind (more than {} waiting); rescanning {} instead.",
                MAX_WAITING,
                abbreviate_home_path(&root)
            );
        }
        for (key, in_flight) in started {
            let checks = self.clone();
            let queue = h.queue.clone();
            let dirty = h.dirty.clone();
            tokio::task::spawn_blocking(move || checks.drain(key, &queue, &dirty, in_flight));
        }
    }

    /// Run the volume's checks until its list is empty, then end its task.
    fn drain(&self, key: Key, queue: &ScanQueue, dirty: &AtomicBool, in_flight: InFlight) {
        loop {
            let work = {
                let mut slots = self.slots();
                match slots.get_mut(&key) {
                    Some(work) if !work.is_empty() => std::mem::take(work),
                    _ => {
                        slots.remove(&key);
                        break;
                    }
                }
            };
            // A panic (logged by the panic hook) loses this round only; later checks
            // still run.
            if catch_unwind(AssertUnwindSafe(|| (self.run)(queue, work))).is_err() {
                mark_dirty(dirty, "a folder check failed");
            }
        }
        in_flight.done();
    }
}

/// Add a check to a volume's list. Past `MAX_WAITING`, an arrival or rescan becomes a
/// rescan of its watch folder, which covers it; returns that folder.
fn add(work: &mut Work, check: Check, entry: Option<&ActiveEntry>) -> Option<PathBuf> {
    let full = work.waiting() >= MAX_WAITING;
    match check {
        Check::Dropped(path) => {
            work.dropped.insert(path);
            return None;
        }
        Check::Arrival(path, created_only) => {
            if let Some(c) = work.arrivals.get_mut(&path) {
                *c &= created_only;
                return None;
            }
            // Every arrival has a watch entry (it is checked only where one applies);
            // without one it is kept rather than lost.
            if !full || entry.is_none() {
                work.arrivals.insert(path, created_only);
                return None;
            }
        }
        Check::Rescan(path) => {
            if !full || entry.is_none() || work.rescans.contains(&path) {
                work.rescans.insert(path);
                return None;
            }
        }
    }
    // The watch folder joins the rescans even past the limit: the list grows by at
    // most the number of entries.
    let root = entry?.canonical.clone();
    work.rescans.insert(root.clone());
    Some(root)
}

/// The deepest entry passing `which` whose folder holds `path`, from the rules in
/// memory (the event loop must not touch the disk). A path in `/System/Volumes/Data`
/// form also matches by its firmlink form, which entries use.
fn entry_for<'a>(
    path: &Path,
    rules: &'a ScanRules,
    which: impl Fn(&ActiveEntry) -> bool,
) -> Option<&'a ActiveEntry> {
    let short = path
        .strip_prefix("/System/Volumes/Data")
        .ok()
        .filter(|rest| !rest.as_os_str().is_empty())
        .map(|rest| Path::new("/").join(rest));
    rules
        .entries()
        .iter()
        .filter(|e| {
            which(e)
                && (path.starts_with(&e.canonical)
                    || short.as_ref().is_some_and(|s| s.starts_with(&e.canonical)))
        })
        .max_by_key(|e| e.canonical.as_os_str().len())
}

/// One round of checks: queue the scans of folders that are still there, and the
/// rescans as one batch (see `ScanQueue::request_all`).
fn run_checks(queue: &ScanQueue, work: Work) {
    for (path, created_only) in work.arrivals {
        queue.request_arrival(path, created_only);
    }
    if work.dropped.is_empty() && work.rescans.is_empty() {
        return;
    }
    let (_, rules) = queue.rules().snapshot();
    let jobs = work
        .dropped
        .iter()
        .flat_map(|p| dropped_jobs(p, &rules))
        .chain(
            work.rescans
                .iter()
                .flat_map(|p| rescan_jobs(Some(p), &rules)),
        );
    queue.request_all(jobs, Kind::Rescan);
}

#[cfg(test)]
mod tests {
    use super::super::events::Backlog;
    use super::*;
    use nfd2nfc_core::config::PathAction;
    use nfd2nfc_core::protect::ProtectRules;
    use nfd2nfc_core::scan::{RulesCell, ScanJob};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use tokio::sync::Semaphore;

    const WAIT: Duration = Duration::from_secs(5);

    fn entry(path: &str, action: PathAction, dev: u64) -> ActiveEntry {
        ActiveEntry {
            canonical: PathBuf::from(path),
            action,
            dev,
        }
    }

    fn rules(entries: Vec<ActiveEntry>) -> ScanRules {
        ScanRules::from_parts(entries, ProtectRules::empty())
    }

    /// Event handling with these entries, and the rules it works with.
    fn handling(checks: Arc<FolderChecks>, entries: Vec<ActiveEntry>) -> (Handling, ScanRules) {
        let h = Handling {
            queue: ScanQueue::new(Arc::new(RulesCell::new(rules(entries.clone())))),
            semaphore: Arc::new(Semaphore::new(1)),
            in_flight: Arc::new(AtomicUsize::new(0)),
            dirty: Arc::new(AtomicBool::new(false)),
            backlog: Arc::new(Backlog::default()),
            checks,
        };
        (h, rules(entries))
    }

    /// A runner that records each round, says it started, and waits to be let go.
    struct Gated {
        checks: Arc<FolderChecks>,
        seen: Arc<Mutex<Vec<Work>>>,
        entered: mpsc::Receiver<()>,
        gate: mpsc::Sender<()>,
    }

    fn gated() -> Gated {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (entered_tx, entered) = mpsc::channel();
        let (gate, gate_rx) = mpsc::channel::<()>();
        let gate_rx = Mutex::new(gate_rx);
        let record = seen.clone();
        let checks = Arc::new(FolderChecks::with_runner(Arc::new(
            move |_: &ScanQueue, work: Work| {
                record.lock().unwrap().push(work);
                entered_tx.send(()).unwrap();
                gate_rx.lock().unwrap().recv_timeout(WAIT).unwrap();
            },
        )));
        Gated {
            checks,
            seen,
            entered,
            gate,
        }
    }

    async fn settled(h: &Handling) {
        let deadline = Instant::now() + WAIT;
        while h.in_flight.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(h.in_flight.load(Ordering::Acquire), 0);
    }

    fn arrival(path: &str, created_only: bool) -> Check {
        Check::Arrival(PathBuf::from(path), created_only)
    }

    #[tokio::test]
    async fn one_task_per_volume_takes_what_waited_meanwhile() {
        let g = gated();
        let (h, rules) = handling(g.checks.clone(), vec![entry("/a", PathAction::Watch, 1)]);
        g.checks.submit(&h, &rules, [arrival("/a/x", true)]);
        g.entered.recv_timeout(WAIT).unwrap();
        // While the first round runs, checks only wait.
        g.checks.submit(&h, &rules, [arrival("/a/y", true)]);
        g.checks
            .submit(&h, &rules, [arrival("/a/y", false), arrival("/a/x", true)]);
        g.checks
            .submit(&h, &rules, [Check::Rescan(PathBuf::from("/a/z"))]);
        assert!(g.entered.try_recv().is_err());
        assert_eq!(h.in_flight.load(Ordering::Acquire), 1);
        g.gate.send(()).unwrap();
        g.entered.recv_timeout(WAIT).unwrap();
        g.gate.send(()).unwrap();
        settled(&h).await;
        assert!(g.checks.slots().is_empty());
        assert!(!h.dirty.load(Ordering::Acquire));

        let seen = g.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(
            seen[0].arrivals,
            HashMap::from([(PathBuf::from("/a/x"), true)])
        );
        // Merged: reported as created only by every event, or not.
        assert_eq!(
            seen[1].arrivals,
            HashMap::from([
                (PathBuf::from("/a/x"), true),
                (PathBuf::from("/a/y"), false)
            ])
        );
        assert_eq!(seen[1].rescans, BTreeSet::from([PathBuf::from("/a/z")]));
    }

    #[tokio::test]
    async fn a_blocked_volume_does_not_hold_back_another() {
        let g = gated();
        let (h, rules) = handling(
            g.checks.clone(),
            vec![
                entry("/a", PathAction::Watch, 1),
                entry("/b", PathAction::Watch, 2),
            ],
        );
        g.checks.submit(&h, &rules, [arrival("/a/x", false)]);
        g.entered.recv_timeout(WAIT).unwrap();
        g.checks.submit(&h, &rules, [arrival("/b/x", false)]);
        // The second volume's task runs while the first one's still waits.
        g.entered.recv_timeout(WAIT).unwrap();
        assert_eq!(h.in_flight.load(Ordering::Acquire), 2);
        g.gate.send(()).unwrap();
        g.gate.send(()).unwrap();
        settled(&h).await;
        assert_eq!(g.seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_panicking_round_marks_the_run_dirty_and_later_checks_still_run() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        let checks = Arc::new(FolderChecks::with_runner(Arc::new(
            move |_: &ScanQueue, work: Work| {
                if work.arrivals.contains_key(Path::new("/a/boom")) {
                    panic!("test panic");
                }
                record.lock().unwrap().push(work);
            },
        )));
        let (h, rules) = handling(checks.clone(), vec![entry("/a", PathAction::Watch, 1)]);
        checks.submit(&h, &rules, [arrival("/a/boom", false)]);
        settled(&h).await;
        assert!(h.dirty.load(Ordering::Acquire));
        checks.submit(&h, &rules, [arrival("/a/ok", false)]);
        settled(&h).await;
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert!(checks.slots().is_empty());
    }

    #[tokio::test]
    async fn past_the_limit_checks_become_a_rescan_of_their_watch_folder() {
        let g = gated();
        let (h, rules) = handling(g.checks.clone(), vec![entry("/a", PathAction::Watch, 1)]);
        g.checks.submit(&h, &rules, [arrival("/a/first", false)]);
        g.entered.recv_timeout(WAIT).unwrap();
        let many = (0..MAX_WAITING + 5).map(|i| arrival(&format!("/a/{i}"), false));
        g.checks.submit(&h, &rules, many);
        g.checks.submit(
            &h,
            &rules,
            [
                Check::Rescan(PathBuf::from("/a/r")),
                Check::Dropped(PathBuf::from("/")),
            ],
        );
        {
            let slots = g.checks.slots();
            let work = &slots[&Some(1)];
            assert_eq!(work.arrivals.len(), MAX_WAITING);
            assert_eq!(work.rescans, BTreeSet::from([PathBuf::from("/a")]));
            // A notice outside every watch entry goes to a list of its own.
            assert_eq!(work.dropped, BTreeSet::new());
        }
        // The notice's task and the second round of /a.
        g.gate.send(()).unwrap();
        for _ in 0..2 {
            g.entered.recv_timeout(WAIT).unwrap();
            g.gate.send(()).unwrap();
        }
        settled(&h).await;
        let seen = g.seen.lock().unwrap();
        assert!(
            seen.iter()
                .any(|w| w.dropped == BTreeSet::from([PathBuf::from("/")]))
        );
    }

    #[tokio::test]
    async fn a_blocked_excluded_share_does_not_hold_back_its_watch_folder() {
        let g = gated();
        let (h, rules) = handling(
            g.checks.clone(),
            vec![
                entry("/w", PathAction::Watch, 1),
                entry("/w/nas", PathAction::Exclude, 9),
            ],
        );
        g.checks
            .submit(&h, &rules, [Check::Dropped(PathBuf::from("/w/nas/x"))]);
        g.entered.recv_timeout(WAIT).unwrap();
        g.checks.submit(&h, &rules, [arrival("/w/y", false)]);
        // The watch folder's task runs while the share's still waits.
        g.entered.recv_timeout(WAIT).unwrap();
        assert_eq!(h.in_flight.load(Ordering::Acquire), 2);
        g.gate.send(()).unwrap();
        g.gate.send(()).unwrap();
        settled(&h).await;
        assert_eq!(g.seen.lock().unwrap().len(), 2);
    }

    #[test]
    fn checks_belong_to_the_volume_of_the_deepest_entry() {
        let rules = rules(vec![
            entry("/w", PathAction::Watch, 1),
            entry("/w/ex", PathAction::Exclude, 9),
            entry("/w/in", PathAction::Watch, 2),
            entry("/Users/me", PathAction::WatchTopLevel, 3),
        ]);
        let dev = |p: &str| entry_for(Path::new(p), &rules, |_| true).map(|e| e.dev);
        let watch = |p: &str| {
            entry_for(Path::new(p), &rules, |e| e.action.is_watch()).map(|e| e.canonical.clone())
        };
        assert_eq!(dev("/w/in/x"), Some(2));
        assert_eq!(dev("/w/in"), Some(2));
        // An exclude decides the volume; past the limit its checks still become a
        // rescan of the watch folder. Prefixes match whole components.
        assert_eq!(dev("/w/ex/x"), Some(9));
        assert_eq!(watch("/w/ex/x"), Some(PathBuf::from("/w")));
        assert_eq!(dev("/w/inner"), Some(1));
        assert_eq!(dev("/System/Volumes/Data/Users/me/a"), Some(3));
        assert_eq!(dev("/System/Volumes/Data"), None);
        assert_eq!(dev("/"), None);
        assert_eq!(dev("/Users"), None);
    }

    #[test]
    fn a_round_queues_scans_of_folders_still_there() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        let sub = dir.join("sub");
        std::fs::create_dir(&sub).unwrap();
        let queue = ScanQueue::new(Arc::new(RulesCell::new(rules(vec![ActiveEntry {
            canonical: dir.clone(),
            action: PathAction::Watch,
            dev: 0,
        }]))));
        let work = Work {
            arrivals: HashMap::from([(sub.clone(), false), (dir.join("missing"), false)]),
            dropped: BTreeSet::new(),
            rescans: BTreeSet::from([sub.clone()]),
        };
        run_checks(&queue, work);
        let jobs = queue.pending_jobs();
        assert!(jobs.contains(&format!("{:?}", ScanJob::Tree(sub.clone()))));
        assert!(jobs.contains(&format!("{:?}", ScanJob::Name(sub.clone()))));
        assert!(!jobs.iter().any(|j| j.contains("missing")));
    }
}
