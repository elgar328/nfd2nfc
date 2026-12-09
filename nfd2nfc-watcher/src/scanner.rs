//! Scan queue and the two scan threads.
//!
//! Every scan the watcher needs (startup, folders that arrived, dropped events,
//! config changes) goes through this queue. Two lanes each run one job at a time on a
//! dedicated thread, so at most two scans ever run at once:
//! - the fast lane takes folders that just arrived, at utility QoS;
//! - the slow lane takes everything else, at background QoS (lowest CPU priority,
//!   throttled disk I/O), most urgent first, and a long walk gives way to a more
//!   urgent job and continues afterwards.
//!
//! Requests are merged: a job already covered by a waiting one is dropped, and a new
//! job absorbs the waiting jobs it covers.

use log::{debug, error, info, warn};
use nfd2nfc_core::config::{ActiveEntry, PathAction};
use nfd2nfc_core::scan::{
    self, RulesCell, ScanJob, ScanOptions, ScanRules, ScanStats, WalkControl,
};
use nfd2nfc_core::utils::{abbreviate_home_path, count, prefer_firmlink_path};
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const STARTUP_DELAY: Duration = Duration::from_secs(5);
const ARRIVAL_SETTLE: Duration = Duration::from_secs(1);
const RESCAN_SETTLE: Duration = Duration::from_secs(1);
const CONFIG_SETTLE: Duration = Duration::from_millis(500);
/// Longest a folder that keeps changing can postpone its scan.
const MAX_WAIT: Duration = Duration::from_secs(30);
/// Shortest time between two rescans of the same folder after dropped events.
const RESCAN_COOLDOWN: Duration = Duration::from_secs(30);
/// How long a folder that was just scanned ignores repeated "created" reports.
const RECENT_CREATED_TTL: Duration = Duration::from_secs(10);
const RECENT_MAX: usize = 10_000;
/// Waiting jobs per lane before they are merged into coarser ones.
const LANE_CAP: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A folder that was moved, copied or extracted into a watched folder.
    Arrival,
    /// The config changed.
    Config,
    /// FSEvents dropped events, or a watch folder was moved or replaced.
    Rescan,
    /// The watcher started.
    Startup,
}

impl Kind {
    fn lane(self) -> usize {
        match self {
            Kind::Arrival => FAST,
            _ => SLOW,
        }
    }

    /// Lower runs first within a lane.
    fn priority(self) -> u8 {
        match self {
            Kind::Arrival | Kind::Config => 0,
            Kind::Rescan => 1,
            Kind::Startup => 2,
        }
    }

    fn settle(self) -> Duration {
        match self {
            Kind::Arrival => ARRIVAL_SETTLE,
            Kind::Config => CONFIG_SETTLE,
            Kind::Rescan => RESCAN_SETTLE,
            Kind::Startup => STARTUP_DELAY,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Kind::Arrival => "new folder",
            Kind::Config => "config change",
            Kind::Rescan => "missed events",
            Kind::Startup => "startup",
        }
    }
}

const FAST: usize = 0;
const SLOW: usize = 1;

struct Pending {
    job: ScanJob,
    kind: Kind,
    ready_at: Instant,
    deadline: Instant,
    /// Earliest time a rescan of this folder may run again (see `RESCAN_COOLDOWN`).
    cooldown: Option<Instant>,
    /// A rescan (or a job that absorbed one): its folder starts a cooldown when done.
    rescan: bool,
    /// Order in which jobs were queued (a merged job keeps the older number, the rest
    /// of a walk the number of its walk). A folder's own name waits only for jobs
    /// queued before it (see `held_names`).
    seq: u64,
}

/// Merge `other` into `into`: the result is as urgent as the more urgent of the
/// two, still waits for a folder that keeps changing (up to the earlier deadline),
/// and a rescan keeps its cooldown.
fn absorb(into: &mut Pending, other: Pending) {
    if other.kind.priority() < into.kind.priority() {
        into.kind = other.kind;
    }
    into.deadline = into.deadline.min(other.deadline);
    into.ready_at = into.ready_at.max(other.ready_at).min(into.deadline);
    into.cooldown = into.cooldown.max(other.cooldown);
    into.rescan |= other.rescan;
    into.seq = into.seq.min(other.seq);
    if into.kind == Kind::Rescan
        && let Some(cooldown) = into.cooldown
    {
        into.ready_at = into.ready_at.max(cooldown);
    }
}

#[derive(Default)]
struct Lane {
    pending: Vec<Pending>,
    /// The running job's folder and `seq`.
    running: Option<(PathBuf, u64)>,
}

#[derive(Default)]
struct State {
    lanes: [Lane; 2],
    /// Folders rescanned after dropped events, and when (used for `RESCAN_COOLDOWN`,
    /// then dropped by `forget_old`).
    recent_rescans: HashMap<PathBuf, Instant>,
    /// Folders scanned as arrivals: (path, inode, rules generation) → when (used for
    /// `RECENT_CREATED_TTL`, then dropped by `forget_old`).
    recent_created: HashMap<(PathBuf, u64, u64), Instant>,
    /// Last `Pending::seq` given out.
    last_seq: u64,
}

impl State {
    fn next_seq(&mut self) -> u64 {
        self.last_seq += 1;
        self.last_seq
    }
}

struct Inner {
    state: Mutex<State>,
    wake: [Condvar; 2],
    rules: Arc<RulesCell>,
    /// Jobs waiting in the fast lane, read without the lock.
    fast_waiting: AtomicUsize,
    /// A scan failed or hit errors during this run.
    dirty: AtomicBool,
    on_startup_done: Mutex<Option<StartupDone>>,
}

/// Called once the startup jobs are done (see `ScanQueue::on_startup_done`).
type StartupDone = Box<dyn FnOnce() + Send>;

/// Handle to the scan queue. Cheap to clone.
#[derive(Clone)]
pub struct ScanQueue {
    inner: Arc<Inner>,
}

impl ScanQueue {
    /// Create the queue and start its two threads. Fails if a thread cannot be started.
    pub fn start(rules: Arc<RulesCell>) -> std::io::Result<ScanQueue> {
        let queue = Self::new(rules);
        for lane in [FAST, SLOW] {
            let q = queue.clone();
            let name = if lane == FAST {
                "nfd2nfc-scan-fast"
            } else {
                "nfd2nfc-scan-slow"
            };
            std::thread::Builder::new()
                .name(name.to_string())
                .spawn(move || q.worker(lane))?;
        }
        Ok(queue)
    }

    /// Create the queue without starting its threads.
    pub(crate) fn new(rules: Arc<RulesCell>) -> ScanQueue {
        ScanQueue {
            inner: Arc::new(Inner {
                state: Mutex::new(State::default()),
                wake: [Condvar::new(), Condvar::new()],
                rules,
                fast_waiting: AtomicUsize::new(0),
                dirty: AtomicBool::new(false),
                on_startup_done: Mutex::new(None),
            }),
        }
    }

    pub fn rules(&self) -> &Arc<RulesCell> {
        &self.inner.rules
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queue a job.
    pub fn request(&self, job: ScanJob, kind: Kind) {
        let now = Instant::now();
        let (_, rules) = self.inner.rules.snapshot();
        let mut state = self.lock();
        let cooldown = match kind {
            Kind::Rescan => state
                .recent_rescans
                .get(job.dir())
                .map(|last| *last + RESCAN_COOLDOWN),
            _ => None,
        };
        let ready_at = (now + kind.settle()).max(cooldown.unwrap_or(now));
        let deadline = if kind == Kind::Arrival {
            now + MAX_WAIT
        } else {
            ready_at
        };
        let seq = state.next_seq();
        insert(
            &mut state,
            &rules,
            Pending {
                job,
                kind,
                ready_at,
                deadline,
                cooldown,
                rescan: kind == Kind::Rescan,
                seq,
            },
        );
        let startup_done = self.after_change(&mut state, &rules);
        drop(state);
        if let Some(f) = startup_done {
            f();
        }
    }

    /// Queue several jobs of one kind: folder names last, the deepest first, so each
    /// name waits for the other jobs among them in and below its folder (a name waits
    /// only for jobs queued before it, see `held_names`).
    pub fn request_all(&self, jobs: impl IntoIterator<Item = ScanJob>, kind: Kind) {
        let (mut names, others): (Vec<ScanJob>, Vec<ScanJob>) = jobs
            .into_iter()
            .partition(|j| matches!(j, ScanJob::Name(_)));
        names.sort_by_key(|j| std::cmp::Reverse(j.dir().components().count()));
        for job in others.into_iter().chain(names) {
            self.request(job, kind);
        }
    }

    /// Queue a scan of a folder that appeared: nothing if it is gone or no longer a
    /// folder (a link to one is not followed). A folder reported again as created
    /// right after its scan is not scanned twice.
    pub fn request_arrival(&self, dir: PathBuf, created_only: bool) {
        let Ok(meta) = std::fs::symlink_metadata(&dir) else {
            return;
        };
        if !meta.is_dir() {
            return;
        }
        if created_only {
            let key = (dir.clone(), meta.ino(), self.inner.rules.generation());
            let state = self.lock();
            if state
                .recent_created
                .get(&key)
                .is_some_and(|t| t.elapsed() < RECENT_CREATED_TTL)
            {
                return;
            }
        }
        self.request(ScanJob::Tree(dir), Kind::Arrival);
    }

    /// Drop the recent scans that no longer matter (an expired arrival or rescan
    /// cooldown changes nothing that runs), so a burst of scans does not keep their
    /// paths. Called regularly from the event loop.
    pub fn forget_old(&self) {
        self.forget_old_at(Instant::now());
    }

    fn forget_old_at(&self, now: Instant) {
        let mut state = self.lock();
        if state.recent_rescans.is_empty() && state.recent_created.is_empty() {
            return;
        }
        forget_expired(&mut state.recent_rescans, RESCAN_COOLDOWN, now);
        forget_expired(&mut state.recent_created, RECENT_CREATED_TTL, now);
    }

    /// No job is waiting or running in either lane.
    pub fn is_idle(&self) -> bool {
        let state = self.lock();
        state
            .lanes
            .iter()
            .all(|l| l.pending.is_empty() && l.running.is_none())
    }

    /// Waiting jobs of both lanes, as `Debug` text (for tests).
    #[cfg(test)]
    pub(crate) fn pending_jobs(&self) -> Vec<String> {
        let state = self.lock();
        let mut jobs: Vec<String> = state
            .lanes
            .iter()
            .flat_map(|l| l.pending.iter().map(|p| format!("{:?}", p.job)))
            .collect();
        jobs.sort();
        jobs
    }

    /// Whether a scan failed or reported errors during this run, so some names may
    /// not have been checked.
    pub fn dirty(&self) -> bool {
        self.inner.dirty.load(Ordering::Acquire)
    }

    /// Call `f` once when the slow lane has nothing left to do. Register it after
    /// requesting the startup jobs: they are done when the slow lane runs dry, however
    /// they were merged with other jobs on the way.
    pub fn on_startup_done(&self, f: impl FnOnce() + Send + 'static) {
        let state = self.lock();
        let slow = &state.lanes[SLOW];
        if slow.running.is_none() && slow.pending.is_empty() {
            drop(state);
            f();
            return;
        }
        // Stored while the state is locked, so `finish` sees it or the lane is busy.
        *self
            .inner
            .on_startup_done
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Box::new(f));
        drop(state);
    }

    /// Whether the startup jobs registered with `on_startup_done` are not done yet.
    /// The slow lane is checked as well: a callback still stored while the lane is
    /// idle has been taken already and is about to run.
    pub fn startup_pending(&self) -> bool {
        let state = self.lock();
        let slow = &state.lanes[SLOW];
        let busy = slow.running.is_some() || !slow.pending.is_empty();
        busy && self
            .inner
            .on_startup_done
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Merge an overfull lane, publish the change and wake the threads. Returns the
    /// startup callback when the slow lane has nothing left to do; the caller runs it
    /// once the state is unlocked.
    #[must_use]
    fn after_change(&self, state: &mut State, rules: &ScanRules) -> Option<StartupDone> {
        for lane in [FAST, SLOW] {
            if state.lanes[lane].pending.len() > LANE_CAP {
                compact(state, lane, rules);
            }
        }
        self.inner
            .fast_waiting
            .store(state.lanes[FAST].pending.len(), Ordering::Release);
        for w in &self.inner.wake {
            w.notify_one();
        }
        // Taken while the state is locked: a callback registered after this point
        // belongs to jobs requested after it. Checked after `compact`, which may have
        // emptied the lane without a `finish` that would report it.
        let slow = &state.lanes[SLOW];
        if slow.running.is_none() && slow.pending.is_empty() {
            self.inner
                .on_startup_done
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
        } else {
            None
        }
    }

    fn worker(&self, lane: usize) {
        set_thread_policies(lane);
        loop {
            let (job, kind, rescan) = self.next_job(lane);
            let dir = job.dir().to_path_buf();
            let ctl = Control {
                queue: self,
                lane,
                kind,
            };
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                scan::run(job, &self.inner.rules, ScanOptions::default(), &ctl)
            }));
            self.finish(lane, kind, rescan, &dir, outcome);
        }
    }

    /// Wait for the next ready job in `lane` and mark it running. Returns the job,
    /// its kind, and whether it does a rescan.
    fn next_job(&self, lane: usize) -> (ScanJob, Kind, bool) {
        let mut state = self.lock();
        loop {
            let now = Instant::now();
            let lane_state = &mut state.lanes[lane];
            if let Some(i) = pick(lane_state, now) {
                let p = lane_state.pending.swap_remove(i);
                lane_state.running = Some((p.job.dir().to_path_buf(), p.seq));
                return (p.job, p.kind, p.rescan);
            }
            let wait = next_wait(lane_state, now);
            state = self.inner.wake[lane]
                .wait_timeout(state, wait)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    fn finish(
        &self,
        lane: usize,
        kind: Kind,
        rescan: bool,
        dir: &Path,
        outcome: std::thread::Result<scan::RunResult>,
    ) {
        let (generation, rules) = self.inner.rules.snapshot();
        // Logging and file system calls are done before the state is locked, so
        // requests from the event loop never wait for them.
        let mut arrival_key = None;
        match &outcome {
            Ok(result) if result.resume.is_none() => {
                log_result(kind, dir, &result.stats);
                if kind == Kind::Arrival
                    && let Ok(meta) = std::fs::symlink_metadata(dir)
                {
                    arrival_key = Some((dir.to_path_buf(), meta.ino(), generation));
                }
            }
            Ok(_) => {}
            Err(_) => error!("Scan of {} failed unexpectedly", abbreviate_home_path(dir)),
        }
        let mut state = self.lock();
        let walk_seq = match state.lanes[lane].running.take() {
            Some((_, seq)) => seq,
            None => state.next_seq(),
        };
        let now = Instant::now();
        match outcome {
            Ok(result) => {
                if result.stats.errors > 0 {
                    self.inner.dirty.store(true, Ordering::Release);
                }
                let finished = result.resume.is_none();
                for job in result.follow_ups {
                    let seq = state.next_seq();
                    insert(&mut state, &rules, pending_now(job, kind, rescan, now, seq));
                }
                if let Some(rest) = result.resume {
                    insert(
                        &mut state,
                        &rules,
                        pending_now(ScanJob::Resume(rest), kind, rescan, now, walk_seq),
                    );
                }
                if finished && rescan {
                    remember(
                        &mut state.recent_rescans,
                        dir.to_path_buf(),
                        now,
                        RESCAN_COOLDOWN,
                    );
                }
                if let Some(key) = arrival_key {
                    remember(&mut state.recent_created, key, now, RECENT_CREATED_TTL);
                }
            }
            Err(_) => {
                self.inner.dirty.store(true, Ordering::Release);
                // The slow lane may have skipped folders while this job was waiting
                // (they were claimed by it), so scan its whole watch folder again.
                if lane == FAST
                    && let Some(root) = rules.governing(dir).map(|e| e.canonical.clone())
                {
                    let seq = state.next_seq();
                    insert(
                        &mut state,
                        &rules,
                        pending_now(ScanJob::Tree(root), Kind::Rescan, true, now, seq),
                    );
                }
            }
        }
        let startup_done = self.after_change(&mut state, &rules);
        drop(state);
        if let Some(f) = startup_done {
            f();
        }
    }

    /// Whether a waiting fast-lane job covers `dir`. A running one does not count: it
    /// may already be past `dir`, or have skipped it under older rules.
    fn claimed_by_fast_lane(&self, dir: &Path) -> bool {
        if self.inner.fast_waiting.load(Ordering::Acquire) == 0 {
            return false;
        }
        let (_, rules) = self.inner.rules.snapshot();
        let state = self.lock();
        state.lanes[FAST]
            .pending
            .iter()
            .filter(|p| p.job.is_tree())
            .any(|p| dir.starts_with(p.job.dir()) && same_governing(&rules, p.job.dir(), dir))
    }

    /// Whether the slow lane has more urgent work ready than `kind`.
    fn urgent_waiting(&self, kind: Kind) -> bool {
        if kind.priority() == 0 {
            return false;
        }
        let now = Instant::now();
        let state = self.lock();
        let slow = &state.lanes[SLOW];
        let urgent: Vec<&Pending> = slow
            .pending
            .iter()
            .filter(|p| p.kind.priority() < kind.priority() && p.ready_at <= now)
            .collect();
        if urgent.iter().any(|p| !is_name(p)) {
            return true;
        }
        if urgent.is_empty() {
            return false;
        }
        // Only names are more urgent: they count only if they may run (a walk must
        // not give way to a name that waits for the walk itself).
        let held = held_names(slow);
        urgent.iter().any(|p| !is_held(p, &held))
    }
}

fn pending_now(job: ScanJob, kind: Kind, rescan: bool, now: Instant, seq: u64) -> Pending {
    Pending {
        job,
        kind,
        ready_at: now,
        deadline: now,
        cooldown: None,
        rescan,
        seq,
    }
}

/// Remember `key` at `now` in a map whose entries matter for `ttl`. `forget_old`
/// keeps such maps small; within one burst they are capped at `RECENT_MAX`: first
/// expired entries go, then all of them if it is still full.
fn remember<K: std::hash::Hash + Eq>(
    map: &mut HashMap<K, Instant>,
    key: K,
    now: Instant,
    ttl: Duration,
) {
    if map.len() >= RECENT_MAX {
        map.retain(|_, t| now.duration_since(*t) < ttl);
        if map.len() >= RECENT_MAX {
            map.clear();
        }
    }
    map.insert(key, now);
}

/// Drop the entries older than `ttl`, and give back the memory the map no longer
/// needs (after a burst it may hold room for thousands).
fn forget_expired<K: std::hash::Hash + Eq>(
    map: &mut HashMap<K, Instant>,
    ttl: Duration,
    now: Instant,
) {
    map.retain(|_, t| now.duration_since(*t) < ttl);
    if map.is_empty() {
        *map = HashMap::new();
    } else if map.capacity() > 4 * map.len() {
        // Shrunk to 1-1.75 times its length: far from shrinking again.
        map.shrink_to_fit();
    }
}

struct Control<'a> {
    queue: &'a ScanQueue,
    lane: usize,
    kind: Kind,
}

impl WalkControl for Control<'_> {
    fn claimed(&self, dir: &Path) -> bool {
        self.lane == SLOW && self.queue.claimed_by_fast_lane(dir)
    }

    fn should_yield(&self) -> bool {
        self.lane == SLOW && self.queue.urgent_waiting(self.kind)
    }
}

fn same_governing(rules: &ScanRules, a: &Path, b: &Path) -> bool {
    let ga = rules.governing(a).map(|e| &e.canonical);
    let gb = rules.governing(b).map(|e| &e.canonical);
    ga.is_some() && ga == gb
}

fn is_name(p: &Pending) -> bool {
    matches!(p.job, ScanJob::Name(_))
}

/// Folders whose own name has to wait in `lane`, each with the oldest `seq` among
/// the jobs it waits for. A `Name` job runs only after the Tree, Children and Resume
/// jobs of its lane at or below its folder (renamed first, the folder would leave their
/// paths stale on a volume that tells Unicode forms apart), and after the names of
/// folders inside it (the deepest name goes first, for the same reason), but only
/// those queued before it: a folder below that keeps changing would otherwise hold
/// its name back for good. The running job is always waited for. Jobs of the other
/// lane are not: an arrival lane that keeps getting work could hold a name back too.
fn held_names(lane: &Lane) -> HashMap<&Path, u64> {
    // Every folder holds its ancestors with the smallest number of the jobs at or
    // below it, so the walk up can stop at a folder that holds with that number
    // or an older one.
    fn hold<'a>(held: &mut HashMap<&'a Path, u64>, from: Option<&'a Path>, seq: u64) {
        for a in from.into_iter().flat_map(Path::ancestors) {
            match held.get_mut(a) {
                Some(oldest) if *oldest <= seq => break,
                Some(oldest) => *oldest = seq,
                None => {
                    held.insert(a, seq);
                }
            }
        }
    }
    let mut held = HashMap::new();
    if !lane.pending.iter().any(is_name) {
        return held;
    }
    for p in &lane.pending {
        match &p.job {
            ScanJob::Name(n) => hold(&mut held, n.parent(), p.seq),
            other => hold(&mut held, Some(other.dir()), p.seq),
        }
    }
    if let Some((dir, _)) = &lane.running {
        // Queued before everything: numbers start at 1.
        hold(&mut held, Some(dir), 0);
    }
    held
}

fn is_held(p: &Pending, held: &HashMap<&Path, u64>) -> bool {
    matches!(&p.job, ScanJob::Name(n) if held.get(n.as_path()).is_some_and(|&oldest| oldest < p.seq))
}

/// The job `next_job` takes now in `lane`: the most urgent ready one, a folder's own
/// name after the other jobs for that folder (see `held_names`).
fn pick(lane: &Lane, now: Instant) -> Option<usize> {
    let held = held_names(lane);
    lane.pending
        .iter()
        .enumerate()
        .filter(|(_, p)| p.ready_at <= now && !is_held(p, &held))
        .min_by_key(|(_, p)| (p.kind.priority(), p.ready_at, is_name(p)))
        .map(|(i, _)| i)
}

/// How long `next_job` waits when nothing can be picked: until the next job that is
/// not held becomes ready. The oldest waiting job is never held, since nothing runs
/// in the lane meanwhile.
fn next_wait(lane: &Lane, now: Instant) -> Duration {
    let held = held_names(lane);
    lane.pending
        .iter()
        .filter(|p| !is_held(p, &held))
        .map(|p| p.ready_at.saturating_duration_since(now))
        .min()
        .unwrap_or(Duration::from_secs(3600))
}

/// Folder whose items a job deals with.
fn scope(job: &ScanJob) -> Option<&Path> {
    match job {
        ScanJob::Name(p) => p.parent(),
        other => Some(other.dir()),
    }
}

/// Whether running `a` also does everything `b` would do.
fn covers(a: &ScanJob, b: &ScanJob, rules: &ScanRules) -> bool {
    match (a, b) {
        // A partly done walk is never merged.
        (ScanJob::Resume(_), _) | (_, ScanJob::Resume(_)) => false,
        (ScanJob::Name(p), ScanJob::Name(q)) => p == q,
        (ScanJob::Name(_), _) => false,
        (ScanJob::Children(d), ScanJob::Children(e)) => d == e,
        (ScanJob::Children(d), ScanJob::Name(q)) => q.parent() == Some(d.as_path()),
        (ScanJob::Children(_), ScanJob::Tree(_)) => false,
        (ScanJob::Tree(d), _) => {
            let Some(s) = scope(b) else { return false };
            s.starts_with(d) && same_governing(rules, d, s)
        }
    }
}

/// Add a job to its lane, merging it with the waiting ones.
fn insert(state: &mut State, rules: &ScanRules, new: Pending) {
    let lane = &mut state.lanes[new.kind.lane()];
    if let Some(p) = lane
        .pending
        .iter_mut()
        .find(|p| covers(&p.job, &new.job, rules))
    {
        absorb(p, new);
        return;
    }
    let mut merged = new;
    let (absorbed, kept): (Vec<Pending>, Vec<Pending>) = std::mem::take(&mut lane.pending)
        .into_iter()
        .partition(|p| covers(&merged.job, &p.job, rules));
    lane.pending = kept;
    for p in absorbed {
        absorb(&mut merged, p);
    }
    lane.pending.push(merged);
}

/// Too many waiting jobs: merge them into their parent folders under the same rule,
/// or, when that is not possible, into their watch folders in the slow lane.
fn compact(state: &mut State, lane: usize, rules: &ScanRules) {
    let jobs = std::mem::take(&mut state.lanes[lane].pending);
    let before = jobs.len();
    let mut to_root = Vec::new();
    for p in jobs {
        // A parent under the same rule, but never the watch folder itself: whole
        // watch folders are scanned in the slow lane.
        let coarser = scope(&p.job).and_then(|s| {
            let parent = s.parent()?;
            let root = &rules.governing(s)?.canonical;
            (parent != root.as_path() && same_governing(rules, parent, s))
                .then(|| ScanJob::Tree(parent.to_path_buf()))
        });
        match coarser {
            Some(job) if state.lanes[lane].pending.len() < LANE_CAP / 2 => {
                insert(state, rules, Pending { job, ..p });
            }
            _ => to_root.push(p),
        }
    }
    for p in to_root {
        let root = scope(&p.job)
            .and_then(|s| rules.governing(s))
            .map(|e| e.canonical.clone());
        if let Some(root) = root {
            insert(
                state,
                rules,
                Pending {
                    job: ScanJob::Tree(root),
                    kind: Kind::Rescan,
                    rescan: true,
                    ..p
                },
            );
        }
    }
    warn!(
        "Too many folders to scan at once ({}); merged them into larger scans.",
        before
    );
}

fn log_result(kind: Kind, dir: &Path, stats: &ScanStats) {
    let where_ = abbreviate_home_path(dir);
    let summary = format!(
        "{} folders, {} items, {} converted in {:.1}s",
        stats.dirs,
        stats.entries,
        stats.converted,
        stats.elapsed.as_secs_f64()
    );
    if kind == Kind::Startup && stats.dirs > 0 {
        info!("Startup scan of {}: {}", where_, summary);
    } else if stats.converted > 0 {
        info!("Scanned {} ({}): {}", where_, kind.label(), summary);
    } else {
        debug!("Scanned {} ({}): {}", where_, kind.label(), summary);
    }
    if stats.skipped_dataless > 0 {
        debug!(
            "Skipped {} not downloaded yet (scan of {})",
            count(stats.skipped_dataless as usize, "folder"),
            where_
        );
    }
    if let Some((path, err)) = &stats.first_error {
        let hint = if stats.permission_errors > 0 {
            " Grant Full Disk Access to nfd2nfc-watcher if folders are not readable."
        } else {
            ""
        };
        warn!(
            "Scan of {}: {} error(s), first: {} — {}.{}",
            where_,
            stats.errors,
            abbreviate_home_path(path),
            err,
            hint
        );
    }
}

// === Thread and process I/O policies ===

const IOPOL_TYPE_VFS_ATIME_UPDATES: libc::c_int = 2;
const IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES: libc::c_int = 3;
const IOPOL_SCOPE_PROCESS: libc::c_int = 0;
const IOPOL_SCOPE_THREAD: libc::c_int = 1;
const IOPOL_ATIME_UPDATES_OFF: libc::c_int = 1;
const IOPOL_MATERIALIZE_DATALESS_FILES_OFF: libc::c_int = 1;

unsafe extern "C" {
    fn setiopolicy_np(iotype: libc::c_int, scope: libc::c_int, policy: libc::c_int) -> libc::c_int;
}

/// Never download cloud placeholders (iCloud etc.) as a side effect of looking at them.
pub fn set_process_io_policy() {
    // SAFETY: plain system call with constant arguments.
    let ret = unsafe {
        setiopolicy_np(
            IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES,
            IOPOL_SCOPE_PROCESS,
            IOPOL_MATERIALIZE_DATALESS_FILES_OFF,
        )
    };
    if ret != 0 {
        debug!(
            "setiopolicy_np (dataless) failed: {}",
            std::io::Error::last_os_error()
        );
    }
}

/// Lower the current thread's priority for scanning (`background` for the slow lane).
pub fn set_scan_thread_policies(background: bool) {
    let qos = if background {
        libc::qos_class_t::QOS_CLASS_BACKGROUND
    } else {
        libc::qos_class_t::QOS_CLASS_UTILITY
    };
    // SAFETY: plain system calls on the current thread with constant arguments.
    unsafe {
        if libc::pthread_set_qos_class_self_np(qos, 0) != 0 {
            debug!("pthread_set_qos_class_self_np failed");
        }
        if setiopolicy_np(
            IOPOL_TYPE_VFS_ATIME_UPDATES,
            IOPOL_SCOPE_THREAD,
            IOPOL_ATIME_UPDATES_OFF,
        ) != 0
        {
            debug!(
                "setiopolicy_np (atime) failed: {}",
                std::io::Error::last_os_error()
            );
        }
    }
}

fn set_thread_policies(lane: usize) {
    set_scan_thread_policies(lane == SLOW);
}

/// The deepest entry passing `which` whose folder holds `path`, from the rules in
/// memory (the event loop must not touch the disk). A path in `/System/Volumes/Data`
/// form also matches by its firmlink form, which entries use.
pub(crate) fn entry_for<'a>(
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

/// Whether a dropped-event notice at `path` can be left alone: the deepest entry
/// holding it is an exclude with no watch entry inside, so nothing there is ever
/// converted. Decided from the rules alone: a share mounted there that stopped
/// answering would hold any lookup, and with it the folder checks of its volume.
fn dropped_inside_exclude(path: &Path, rules: &ScanRules) -> bool {
    let Some(e) = entry_for(path, rules, |_| true) else {
        return false;
    };
    // A watch entry for the same folder cannot be active beside the exclude.
    e.action == PathAction::Exclude
        && !rules
            .entries()
            .iter()
            .any(|w| w.action.is_watch() && w.canonical.starts_with(&e.canonical))
}

/// Jobs that rescan after FSEvents reported dropped events at `path`. A path that is
/// not inside a watched folder and holds none (a form the rules do not recognize)
/// rescans every watched folder, so nothing that was missed is left out. One at or
/// inside an exclude with no watch entry inside makes none, without touching the disk.
pub fn dropped_jobs(path: &Path, rules: &ScanRules) -> Vec<ScanJob> {
    if dropped_inside_exclude(path, rules) {
        debug!(
            "Events were dropped at {}, inside an exclude; nothing to rescan.",
            abbreviate_home_path(path)
        );
        return Vec::new();
    }
    let path = prefer_firmlink_path(path.to_path_buf());
    let related = rules
        .entries()
        .iter()
        .any(|e| path.starts_with(&e.canonical) || e.canonical.starts_with(&path));
    if !related {
        warn!(
            "Events were dropped at {}, outside the watch paths. Rescanning watch paths.",
            abbreviate_home_path(&path)
        );
        return rules.startup_jobs();
    }
    rescan_jobs(Some(&path), rules)
}

/// Jobs that rescan after FSEvents reported dropped events at `path`, or a change of
/// the watch root `path` (`None` when our own channel overflowed and the path is
/// unknown).
pub fn rescan_jobs(path: Option<&Path>, rules: &ScanRules) -> Vec<ScanJob> {
    let Some(path) = path else {
        return rules.startup_jobs();
    };
    let dir = if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    // Every watched folder at or below the reported one (e.g. `/` or a parent).
    let mut jobs: Vec<ScanJob> = rules
        .startup_jobs()
        .into_iter()
        .filter(|j| j.dir().starts_with(dir))
        .collect();
    match rules.governing(dir) {
        Some(e) if e.action == PathAction::Watch => jobs.push(ScanJob::Tree(dir.to_path_buf())),
        Some(e) if e.action == PathAction::WatchTopLevel => {
            jobs.push(ScanJob::Children(dir.to_path_buf()))
        }
        _ => {}
    }
    jobs.push(ScanJob::Name(dir.to_path_buf()));
    jobs
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfd2nfc_core::config::ActiveEntry;
    use nfd2nfc_core::protect::ProtectRules;

    fn rules(entries: &[(&str, PathAction)]) -> ScanRules {
        ScanRules::from_parts(
            entries
                .iter()
                .map(|(p, a)| ActiveEntry {
                    canonical: PathBuf::from(p),
                    action: *a,
                    dev: 0,
                })
                .collect(),
            ProtectRules::empty(),
        )
    }

    fn tree(p: &str) -> ScanJob {
        ScanJob::Tree(PathBuf::from(p))
    }

    fn queue(r: ScanRules) -> ScanQueue {
        ScanQueue::new(Arc::new(RulesCell::new(r)))
    }

    impl ScanQueue {
        /// Take the most urgent waiting job in `lane` as if it were ready.
        fn next_job_now(&self, lane: usize) -> Option<(ScanJob, Kind, bool)> {
            {
                let mut state = self.lock();
                let now = Instant::now();
                for p in &mut state.lanes[lane].pending {
                    p.ready_at = now;
                }
                if state.lanes[lane].pending.is_empty() {
                    return None;
                }
            }
            Some(self.next_job(lane))
        }
    }

    fn pending_dirs(q: &ScanQueue, lane: usize) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = q.lock().lanes[lane]
            .pending
            .iter()
            .map(|p| p.job.dir().to_path_buf())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn covers_needs_the_same_rule() {
        let r = rules(&[
            ("/w", PathAction::Watch),
            ("/w/a/ex", PathAction::Exclude),
            ("/w/a/ex/w3", PathAction::Watch),
            ("/w/t", PathAction::WatchTopLevel),
        ]);
        assert!(covers(&tree("/w"), &tree("/w/a/b"), &r));
        assert!(covers(&tree("/w"), &ScanJob::Name("/w/a".into()), &r));
        // Another entry in between: the outer walk stops there.
        assert!(!covers(&tree("/w/a"), &tree("/w/a/ex/w3"), &r));
        assert!(!covers(&tree("/w"), &ScanJob::Children("/w/t".into()), &r));
        // A tree does not cover its own folder's name.
        assert!(!covers(&tree("/w/a"), &ScanJob::Name("/w/a".into()), &r));
    }

    #[test]
    fn arrivals_only_for_folders() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        let file = dir.join("file");
        std::fs::write(&file, "x").unwrap();
        let sub = dir.join("sub");
        std::fs::create_dir(&sub).unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&sub, &link).unwrap();
        let q = queue(rules(&[(dir.to_str().unwrap(), PathAction::Watch)]));
        for path in [file, link, dir.join("missing")] {
            q.request_arrival(path, false);
        }
        assert!(pending_dirs(&q, FAST).is_empty());
        q.request_arrival(sub.clone(), true);
        assert_eq!(pending_dirs(&q, FAST), vec![sub]);
    }

    #[test]
    fn merges_and_absorbs() {
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        q.request(tree("/w/a/b"), Kind::Arrival);
        q.request(tree("/w/a/b/c"), Kind::Arrival);
        assert_eq!(pending_dirs(&q, FAST), vec![PathBuf::from("/w/a/b")]);
        q.request(tree("/w/a"), Kind::Arrival);
        assert_eq!(pending_dirs(&q, FAST), vec![PathBuf::from("/w/a")]);
        // Lanes are separate.
        q.request(tree("/w/a/x"), Kind::Startup);
        assert_eq!(pending_dirs(&q, SLOW), vec![PathBuf::from("/w/a/x")]);
    }

    #[test]
    fn claimed_matches_covers() {
        // Scenario from review: a fast job on /w/a must not hide a nested watch entry.
        let q = queue(rules(&[
            ("/w", PathAction::Watch),
            ("/w/a/ex", PathAction::Exclude),
            ("/w/a/ex/w3", PathAction::Watch),
        ]));
        q.request(tree("/w/a"), Kind::Arrival);
        assert!(q.claimed_by_fast_lane(Path::new("/w/a/b")));
        assert!(!q.claimed_by_fast_lane(Path::new("/w/a/ex/w3")));
        assert!(!q.claimed_by_fast_lane(Path::new("/w/other")));

        // Once it runs, it no longer claims anything.
        let (job, kind, _) = q.next_job_now(FAST).expect("ready");
        assert_eq!((job.dir(), kind), (Path::new("/w/a"), Kind::Arrival));
        assert!(!q.claimed_by_fast_lane(Path::new("/w/a/b")));
    }

    #[test]
    fn startup_done_after_absorbed_startup_job() {
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        q.request(tree("/w"), Kind::Startup);
        let done = Arc::new(AtomicBool::new(false));
        let d = done.clone();
        q.on_startup_done(move || d.store(true, Ordering::Release));
        assert!(q.startup_pending());
        // A config change absorbs the waiting startup job.
        q.request(tree("/w"), Kind::Config);
        let (job, kind, rescan) = q.next_job_now(SLOW).expect("ready");
        assert_eq!(kind, Kind::Config);
        assert!(q.startup_pending());
        let dir = job.dir().to_path_buf();
        q.finish(SLOW, kind, rescan, &dir, Ok(scan::RunResult::default()));
        assert!(done.load(Ordering::Acquire));
        assert!(!q.startup_pending());
    }

    #[test]
    fn startup_done_when_compaction_empties_the_slow_lane() {
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        q.request(tree("/w"), Kind::Startup);
        let done = Arc::new(AtomicBool::new(false));
        let d = done.clone();
        q.on_startup_done(move || d.store(true, Ordering::Release));
        assert!(q.startup_pending());
        // No entry governs any waiting job any more: merging them drops them all.
        q.rules()
            .replace(ScanRules::from_parts(Vec::new(), ProtectRules::empty()));
        // With the startup job, the last request makes the lane overfull.
        for i in 0..LANE_CAP {
            q.request(tree(&format!("/x/{i}")), Kind::Rescan);
        }
        assert!(pending_dirs(&q, SLOW).is_empty());
        assert!(done.load(Ordering::Acquire));
        assert!(!q.startup_pending());
    }

    #[test]
    fn startup_done_runs_at_once_when_nothing_waits() {
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        let done = Arc::new(AtomicBool::new(false));
        let d = done.clone();
        q.on_startup_done(move || d.store(true, Ordering::Release));
        assert!(done.load(Ordering::Acquire));
        assert!(!q.startup_pending());
    }

    #[test]
    fn overflow_merges_into_parents_then_roots() {
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        for i in 0..(LANE_CAP + 1) {
            q.request(tree(&format!("/w/p/{i}")), Kind::Arrival);
        }
        // All siblings merge into their parent.
        assert_eq!(pending_dirs(&q, FAST), vec![PathBuf::from("/w/p")]);

        // Direct children of the root cannot merge into a parent under the same rule
        // except the root itself.
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        for i in 0..(LANE_CAP + 1) {
            q.request(tree(&format!("/w/{i}")), Kind::Arrival);
        }
        assert!(pending_dirs(&q, FAST).is_empty());
        assert_eq!(pending_dirs(&q, SLOW), vec![PathBuf::from("/w")]);
    }

    #[test]
    fn more_urgent_work_makes_startup_yield() {
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        assert!(!q.urgent_waiting(Kind::Startup));
        {
            let mut s = q.lock();
            let now = Instant::now();
            s.lanes[SLOW]
                .pending
                .push(pending_now(tree("/w/x"), Kind::Config, false, now, 1));
        }
        assert!(q.urgent_waiting(Kind::Startup));
        assert!(!q.urgent_waiting(Kind::Config));
    }

    fn name(p: &str) -> ScanJob {
        ScanJob::Name(PathBuf::from(p))
    }

    /// Put a job into `lane` as it is, ready at `ready_at`.
    fn push(q: &ScanQueue, lane: usize, job: ScanJob, kind: Kind, ready_at: Instant) {
        let mut state = q.lock();
        let seq = state.next_seq();
        state.lanes[lane]
            .pending
            .push(pending_now(job, kind, false, ready_at, seq));
    }

    /// The job `next_job` would take now in `lane`, as `Debug` text.
    fn picked(q: &ScanQueue, lane: usize, now: Instant) -> Option<String> {
        let state = q.lock();
        let lane = &state.lanes[lane];
        pick(lane, now).map(|i| format!("{:?}", lane.pending[i].job))
    }

    #[test]
    fn a_name_runs_after_the_tree_of_its_folder() {
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        // Requested first, so it would win a tie by its place in the list (and it is
        // not held: the tree was queued after it).
        q.request(name("/w/d"), Kind::Rescan);
        q.request(tree("/w/d"), Kind::Rescan);
        let (job, kind, rescan) = q.next_job_now(SLOW).expect("ready");
        assert_eq!(format!("{job:?}"), format!("{:?}", tree("/w/d")));
        let dir = job.dir().to_path_buf();
        q.finish(SLOW, kind, rescan, &dir, Ok(scan::RunResult::default()));
        let (job, _, _) = q.next_job_now(SLOW).expect("ready");
        assert_eq!(format!("{job:?}"), format!("{:?}", name("/w/d")));
    }

    #[test]
    fn a_name_waits_for_a_later_or_less_urgent_tree() {
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        let now = Instant::now();
        push(
            &q,
            SLOW,
            tree("/w/d"),
            Kind::Startup,
            now + Duration::from_secs(60),
        );
        push(&q, SLOW, name("/w/d"), Kind::Config, now);
        assert_eq!(picked(&q, SLOW, now), None);
        // Waits for the tree, not for the held name (which would spin).
        assert!(next_wait(&q.lock().lanes[SLOW], now) > Duration::from_secs(50));
        // Ready: the tree goes first although the name is more urgent.
        assert_eq!(
            picked(&q, SLOW, now + Duration::from_secs(60)),
            Some(format!("{:?}", tree("/w/d")))
        );
    }

    #[test]
    fn a_name_waits_for_jobs_below_its_folder() {
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        let now = Instant::now();
        push(&q, SLOW, tree("/w/a/b"), Kind::Rescan, now);
        push(&q, SLOW, name("/w/a"), Kind::Config, now);
        assert_eq!(picked(&q, SLOW, now), Some(format!("{:?}", tree("/w/a/b"))));

        // Unrelated folders do not hold it.
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        push(&q, SLOW, name("/w/a"), Kind::Config, now);
        push(&q, SLOW, tree("/w/x"), Kind::Rescan, now);
        push(&q, SLOW, tree("/w/ab"), Kind::Rescan, now);
        assert_eq!(picked(&q, SLOW, now), Some(format!("{:?}", name("/w/a"))));
    }

    #[test]
    fn the_deepest_name_goes_first() {
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        let now = Instant::now();
        // Queued deepest first, as `request_all` does.
        push(
            &q,
            SLOW,
            name("/w/a/b/c"),
            Kind::Config,
            now + Duration::from_secs(30),
        );
        push(
            &q,
            SLOW,
            name("/w/a/b"),
            Kind::Config,
            now + Duration::from_secs(60),
        );
        push(&q, SLOW, name("/w/a"), Kind::Config, now);
        // Only the deepest may run; the wait is for it, not for the held ones.
        assert_eq!(picked(&q, SLOW, now), None);
        let wait = next_wait(&q.lock().lanes[SLOW], now);
        assert!(wait > Duration::from_secs(29) && wait <= Duration::from_secs(30));
        let later = now + Duration::from_secs(60);
        assert_eq!(
            picked(&q, SLOW, later),
            Some(format!("{:?}", name("/w/a/b/c")))
        );
        for expected in ["/w/a/b/c", "/w/a/b", "/w/a"] {
            let (job, kind, rescan) = q.next_job_now(SLOW).expect("ready");
            assert_eq!(format!("{job:?}"), format!("{:?}", name(expected)));
            let dir = job.dir().to_path_buf();
            q.finish(SLOW, kind, rescan, &dir, Ok(scan::RunResult::default()));
        }
        assert!(q.is_idle());
    }

    #[test]
    fn a_name_is_not_held_by_jobs_queued_after_it() {
        // A folder below keeps changing: each rescan of it is requested again (and
        // cools down) while the name of the folder above waits.
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        q.request(name("/w/d"), Kind::Rescan);
        q.request(tree("/w/d/build"), Kind::Rescan);
        for _ in 0..3 {
            let (job, kind, rescan) = q.next_job_now(SLOW).expect("ready");
            assert_eq!(format!("{job:?}"), format!("{:?}", tree("/w/d/build")));
            q.request(tree("/w/d/build"), Kind::Rescan);
            let dir = job.dir().to_path_buf();
            q.finish(SLOW, kind, rescan, &dir, Ok(scan::RunResult::default()));
            // The name is ready and only a later rescan is waiting.
            let now = Instant::now() + Duration::from_secs(2);
            if picked(&q, SLOW, now) == Some(format!("{:?}", name("/w/d"))) {
                return;
            }
        }
        panic!("the folder's name never ran");
    }

    #[test]
    fn a_batch_queues_names_last_and_deepest_first() {
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        q.request_all([name("/w/a"), tree("/w/a/b"), name("/w/a/b")], Kind::Config);
        for expected in [tree("/w/a/b"), name("/w/a/b"), name("/w/a")] {
            let (job, kind, rescan) = q.next_job_now(SLOW).expect("ready");
            assert_eq!(format!("{job:?}"), format!("{expected:?}"));
            let dir = job.dir().to_path_buf();
            q.finish(SLOW, kind, rescan, &dir, Ok(scan::RunResult::default()));
        }
    }

    #[test]
    fn a_later_deeper_name_does_not_hold_an_older_one() {
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        let now = Instant::now();
        push(&q, SLOW, name("/w/a"), Kind::Config, now);
        push(
            &q,
            SLOW,
            name("/w/a/b"),
            Kind::Config,
            now + Duration::from_secs(5),
        );
        assert_eq!(picked(&q, SLOW, now), Some(format!("{:?}", name("/w/a"))));
    }

    #[test]
    fn a_held_name_does_not_make_a_walk_yield() {
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        let now = Instant::now();
        q.lock().lanes[SLOW].running = Some((PathBuf::from("/w/d"), 0));
        push(&q, SLOW, name("/w/d"), Kind::Config, now);
        assert!(!q.urgent_waiting(Kind::Startup));
        push(&q, SLOW, name("/w/x"), Kind::Config, now);
        assert!(q.urgent_waiting(Kind::Startup));
        assert!(!q.urgent_waiting(Kind::Config));
    }

    /// The one waiting job in `lane`: (kind, ready in at most, rescan).
    fn only_pending(q: &ScanQueue, lane: usize) -> (Kind, Duration, bool) {
        let state = q.lock();
        let pending = &state.lanes[lane].pending;
        assert_eq!(pending.len(), 1);
        let p = &pending[0];
        (
            p.kind,
            p.ready_at.saturating_duration_since(Instant::now()),
            p.rescan,
        )
    }

    fn cooling_down(q: &ScanQueue, dir: &str) {
        q.lock()
            .recent_rescans
            .insert(PathBuf::from(dir), Instant::now());
    }

    #[test]
    fn config_change_is_not_held_back_by_a_cooling_rescan() {
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        cooling_down(&q, "/w");
        q.request(tree("/w"), Kind::Rescan);
        assert!(only_pending(&q, SLOW).1 > Duration::from_secs(20));
        // Covered by the waiting rescan, which takes over the urgency.
        q.request(tree("/w/x"), Kind::Config);
        let (kind, wait, rescan) = only_pending(&q, SLOW);
        assert_eq!(kind, Kind::Config);
        assert!(wait <= CONFIG_SETTLE, "{wait:?}");
        assert!(rescan);

        // The other way round: the rescan absorbs the waiting config job.
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        cooling_down(&q, "/w");
        q.request(tree("/w/x"), Kind::Config);
        q.request(tree("/w"), Kind::Rescan);
        let (kind, wait, rescan) = only_pending(&q, SLOW);
        assert_eq!(kind, Kind::Config);
        assert!(wait <= CONFIG_SETTLE, "{wait:?}");
        assert!(rescan);
    }

    #[test]
    fn merged_rescans_keep_their_cooldown() {
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        cooling_down(&q, "/w");
        q.request(tree("/w"), Kind::Rescan);
        q.request(tree("/w/x"), Kind::Rescan);
        q.request(tree("/w"), Kind::Rescan);
        let (kind, wait, _) = only_pending(&q, SLOW);
        assert_eq!(kind, Kind::Rescan);
        assert!(wait > Duration::from_secs(20), "{wait:?}");

        // A waiting rescan of a subfolder absorbed by a cooling one: still waits.
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        cooling_down(&q, "/w");
        q.request(tree("/w/x"), Kind::Rescan);
        q.request(tree("/w"), Kind::Rescan);
        assert!(only_pending(&q, SLOW).1 > Duration::from_secs(20));
    }

    #[test]
    fn startup_job_absorbed_by_config_runs_soon() {
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        q.request(tree("/w"), Kind::Startup);
        q.request(tree("/w/x"), Kind::Config);
        let (kind, wait, _) = only_pending(&q, SLOW);
        assert_eq!(kind, Kind::Config);
        assert!(wait <= CONFIG_SETTLE, "{wait:?}");
    }

    #[test]
    fn arrivals_still_wait_for_a_folder_that_keeps_changing() {
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        q.request(tree("/w/a"), Kind::Arrival);
        let deadline = q.lock().lanes[FAST].pending[0].deadline;
        std::thread::sleep(Duration::from_millis(20));
        q.request(tree("/w/a/b"), Kind::Arrival);
        let state = q.lock();
        let p = &state.lanes[FAST].pending[0];
        assert_eq!(p.deadline, deadline);
        // Pushed back by the later report.
        assert!(p.ready_at > deadline - MAX_WAIT + ARRIVAL_SETTLE);
    }

    #[test]
    fn recent_scans_are_forgotten_once_they_no_longer_matter() {
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        let t = Instant::now();
        {
            let mut state = q.lock();
            state.recent_rescans.insert(PathBuf::from("/w/r"), t);
            state
                .recent_created
                .insert((PathBuf::from("/w/c"), 1, 0), t);
        }
        let sizes = |q: &ScanQueue| {
            let state = q.lock();
            (state.recent_rescans.len(), state.recent_created.len())
        };
        q.forget_old_at(t + Duration::from_secs(9));
        assert_eq!(sizes(&q), (1, 1));
        q.forget_old_at(t + Duration::from_secs(11));
        assert_eq!(sizes(&q), (1, 0));
        q.forget_old_at(t + Duration::from_secs(29));
        assert_eq!(sizes(&q), (1, 0));
        q.forget_old_at(t + Duration::from_secs(31));
        assert_eq!(sizes(&q), (0, 0));
    }

    /// After a burst the maps give back the room they took.
    #[test]
    fn forgotten_scans_give_back_their_memory() {
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        let t = Instant::now();
        let fill = |q: &ScanQueue, fresh: usize| {
            let mut state = q.lock();
            for i in 0..1000 {
                state
                    .recent_rescans
                    .insert(PathBuf::from(format!("/w/{i}")), t);
            }
            for i in 0..fresh {
                let at = t + Duration::from_secs(25);
                state
                    .recent_rescans
                    .insert(PathBuf::from(format!("/w/new{i}")), at);
            }
        };
        let later = t + Duration::from_secs(31);

        fill(&q, 0);
        q.forget_old_at(later);
        assert_eq!(q.lock().recent_rescans.capacity(), 0);

        fill(&q, 10);
        q.forget_old_at(later);
        let state = q.lock();
        assert_eq!(state.recent_rescans.len(), 10);
        assert!(state.recent_rescans.capacity() <= 4 * 10);
    }

    #[test]
    fn a_cooldown_still_running_is_not_forgotten() {
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        cooling_down(&q, "/w");
        q.forget_old();
        q.request(tree("/w"), Kind::Rescan);
        assert!(only_pending(&q, SLOW).1 > Duration::from_secs(20));
    }

    #[test]
    fn finished_rescan_starts_a_cooldown_whatever_its_kind() {
        let q = queue(rules(&[("/w", PathAction::Watch)]));
        q.request(tree("/w"), Kind::Rescan);
        q.request(tree("/w/x"), Kind::Config);
        let (job, kind, rescan) = q.next_job_now(SLOW).expect("ready");
        assert_eq!((kind, rescan), (Kind::Config, true));
        let dir = job.dir().to_path_buf();
        q.finish(SLOW, kind, rescan, &dir, Ok(scan::RunResult::default()));
        assert!(q.lock().recent_rescans.contains_key(Path::new("/w")));
    }

    #[test]
    fn dropped_events_outside_the_rules_rescan_everything() {
        let r = rules(&[("/w", PathAction::Watch), ("/t", PathAction::WatchTopLevel)]);
        let jobs = |p: &str| {
            let mut v: Vec<String> = dropped_jobs(Path::new(p), &r)
                .iter()
                .map(|j| format!("{:?}", j))
                .collect();
            v.sort();
            v
        };
        let everything = vec!["Children(\"/t\")".to_string(), "Tree(\"/w\")".to_string()];
        assert_eq!(jobs("/elsewhere/x"), everything);
        // Inside a top-level entry: only a name there (of the folder, since the
        // path does not exist), as before.
        assert_eq!(jobs("/t/a/b"), vec!["Name(\"/t/a\")".to_string()]);
        // A parent of watched folders covers them.
        assert!(jobs("/").contains(&"Tree(\"/w\")".to_string()));
    }

    #[test]
    fn dropped_events_under_the_data_volume_path_match_firmlinked_entries() {
        let home = std::fs::canonicalize(&*nfd2nfc_core::constants::HOME_DIR).unwrap();
        let home_str = home.to_string_lossy().to_string();
        let r = rules(&[(home_str.as_str(), PathAction::Watch)]);
        let long = Path::new("/System/Volumes/Data").join(home.strip_prefix("/").unwrap());
        let jobs = dropped_jobs(&long, &r);
        assert!(
            jobs.iter()
                .any(|j| matches!(j, ScanJob::Tree(p) if *p == home)),
            "{jobs:?}"
        );
        assert!(
            !jobs
                .iter()
                .any(|j| j.dir().starts_with("/System/Volumes/Data")),
            "{jobs:?}"
        );
    }

    #[test]
    fn dropped_events_inside_an_exclude_make_no_jobs() {
        let r = rules(&[
            ("/w", PathAction::Watch),
            ("/w/x", PathAction::Exclude),
            ("/w/x/r", PathAction::Watch),
            ("/w/z", PathAction::Exclude),
        ]);
        let jobs = |p: &str| {
            dropped_jobs(Path::new(p), &r)
                .iter()
                .map(|j| format!("{:?}", j))
                .collect::<Vec<_>>()
        };
        // An exclude without a watch entry inside: nothing, the folder itself too, also
        // in the data volume form.
        assert!(jobs("/w/z/nas/sub").is_empty());
        assert!(jobs("/w/z").is_empty());
        assert!(jobs("/System/Volumes/Data/w/z/nas").is_empty());
        // An exclude that holds a watch entry is looked at as before.
        assert!(jobs("/w/x/a").contains(&"Tree(\"/w/x/r\")".to_string()));
        assert!(!jobs("/w/x/r/a").is_empty());
        // Folders are matched whole.
        assert!(!jobs("/w/zz/a").is_empty());
    }

    #[test]
    fn rescan_targets() {
        let r = rules(&[
            ("/w", PathAction::Watch),
            ("/w/d", PathAction::Watch),
            ("/t", PathAction::WatchTopLevel),
        ]);
        let dirs = |p: Option<&str>| {
            let mut v: Vec<String> = rescan_jobs(p.map(Path::new), &r)
                .iter()
                .map(|j| format!("{:?}", j))
                .collect();
            v.sort();
            v
        };
        // `/` covers every watched folder.
        let root = dirs(Some("/"));
        assert!(root.iter().any(|j| j.contains("\"/w\"")));
        assert!(root.iter().any(|j| j.contains("\"/t\"")));
        // A missing path is replaced by its folder: here the top-level entry itself.
        let t = dirs(Some("/t/x"));
        assert!(t.iter().any(|j| j == "Children(\"/t\")"), "{t:?}");
        // Overflow: everything.
        assert_eq!(dirs(None).len(), 3);
    }
}
