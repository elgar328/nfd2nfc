//! Lightweight background scanner used by the watcher.
//!
//! The scanner walks watched folders and converts NFD names with the same decisions
//! as event handling (`config::should_convert`, and `should_convert_on_disk` right
//! before a rename). It is built to stay cheap on large trees:
//! - one thread, depth-first, no parallelism;
//! - a file whose name has nothing to compose costs nothing beyond reading the directory
//!   (its type comes from readdir) and is not kept in memory, and most names are
//!   ASCII;
//! - protected and excluded folders are skipped with everything inside them;
//! - path patterns are only compared while one can still match below a folder.
//!
//! Each directory is read completely before anything in it is renamed, because
//! changing a directory while iterating it is unspecified.

use crate::config::{ActiveEntry, Config, PathAction, contains_entry, entry_for_children};
use crate::dirread::{DirItem, DirRead, SF_DATALESS, read_dir_checked_keeping};
use crate::normalizer::{
    NormalizationTarget, RenameOutcome, is_composed, rename_checked, stored_path,
};
use crate::protect::{ProtectRules, norm, path_key};
use crate::utils::abbreviate_home_path;
use log::info;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::macos::fs::MetadataExt as _;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Rules a scan works with, built from one config.
#[derive(Debug)]
pub struct ScanRules {
    entries: Vec<ActiveEntry>,
    entry_dirs: HashSet<PathBuf>,
    protect: ProtectRules,
}

impl ScanRules {
    pub fn new(config: &Config) -> Self {
        Self::from_parts(config.active_entries(), config.watch_protect_rules())
    }

    pub fn from_parts(entries: Vec<ActiveEntry>, protect: ProtectRules) -> Self {
        let entry_dirs = entries.iter().map(|e| e.canonical.clone()).collect();
        Self {
            entries,
            entry_dirs,
            protect,
        }
    }

    pub fn entries(&self) -> &[ActiveEntry] {
        &self.entries
    }

    pub fn protect(&self) -> &ProtectRules {
        &self.protect
    }

    /// The entry whose rule applies to the items directly inside `dir`.
    pub fn governing(&self, dir: &Path) -> Option<&ActiveEntry> {
        entry_for_children(dir, &self.entries)
    }

    /// Jobs that scan every watched folder (startup).
    pub fn startup_jobs(&self) -> Vec<ScanJob> {
        self.entries.iter().filter_map(job_for_entry).collect()
    }
}

fn job_for_entry(e: &ActiveEntry) -> Option<ScanJob> {
    match e.action {
        PathAction::Watch => Some(ScanJob::Tree(e.canonical.clone())),
        PathAction::WatchTopLevel => Some(ScanJob::Children(e.canonical.clone())),
        PathAction::Exclude => None,
    }
}

/// Fingerprint of the rules a watcher applies: entries with the inode of their
/// folder, and the protect keys. Two configs with the same text can still differ
/// here (a watch path that appeared, a symlink retargeted, a folder replaced).
pub fn rules_fingerprint(entries: &[(ActiveEntry, u64)], protect: &ProtectRules) -> String {
    let mut parts: Vec<String> = entries
        .iter()
        .map(|(e, ino)| format!("e:{}:{:?}:{}", e.canonical.display(), e.action, ino))
        .collect();
    parts.sort();
    parts.extend(protect.keys());
    crate::utils::config_hash(&parts.join("\n"))
}

/// Entries with the inode of their folder (0 if it cannot be read).
pub fn with_inodes(entries: &[ActiveEntry]) -> Vec<(ActiveEntry, u64)> {
    entries
        .iter()
        .map(|e| {
            let ino = fs::symlink_metadata(&e.canonical)
                .map(|m| m.ino())
                .unwrap_or(0);
            (e.clone(), ino)
        })
        .collect()
}

/// Scan rules shared with the scan threads, swapped as a whole when the config changes.
#[derive(Debug)]
pub struct RulesCell {
    current: Mutex<(u64, Arc<ScanRules>)>,
    generation: AtomicU64,
}

impl RulesCell {
    pub fn new(rules: ScanRules) -> Self {
        Self {
            current: Mutex::new((0, Arc::new(rules))),
            generation: AtomicU64::new(0),
        }
    }

    /// Install new rules. Running walks re-check their folders before going on.
    pub fn replace(&self, rules: ScanRules) {
        let mut cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
        let next = cur.0 + 1;
        *cur = (next, Arc::new(rules));
        self.generation.store(next, Ordering::Release);
    }

    /// The current rules and their generation, read together.
    pub fn snapshot(&self) -> (u64, Arc<ScanRules>) {
        let cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
        (cur.0, cur.1.clone())
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
}

/// One unit of scan work.
#[derive(Debug)]
pub enum ScanJob {
    /// Everything below the folder (stops at other entries' folders).
    Tree(PathBuf),
    /// Only the items directly inside the folder.
    Children(PathBuf),
    /// Only this item's own name.
    Name(PathBuf),
    /// The rest of a walk that gave way to more urgent work.
    Resume(Box<WalkState>),
}

impl ScanJob {
    /// The folder (or item) the job is about.
    pub fn dir(&self) -> &Path {
        match self {
            ScanJob::Tree(p) | ScanJob::Children(p) | ScanJob::Name(p) => p,
            ScanJob::Resume(w) => &w.dir,
        }
    }

    pub fn is_tree(&self) -> bool {
        matches!(self, ScanJob::Tree(_) | ScanJob::Resume(_))
    }
}

/// How the walker asks its owner about other work.
pub trait WalkControl {
    /// Another job will handle this folder; skip it.
    fn claimed(&self, _dir: &Path) -> bool {
        false
    }
    /// More urgent work is waiting; stop at the next folder and hand back the rest.
    fn should_yield(&self) -> bool {
        false
    }
}

/// Control that never skips or yields.
pub struct NoControl;
impl WalkControl for NoControl {}

#[derive(Debug, Clone, Copy, Default)]
pub struct ScanOptions {
    /// Count what would be converted without renaming anything.
    pub dry_run: bool,
}

#[derive(Debug, Default, Clone)]
pub struct ScanStats {
    pub dirs: u64,
    /// Every item in the folders read, including those not kept for a closer look.
    pub entries: u64,
    /// NFD names found that the rules allow converting (renamed, or counted in a dry run).
    pub converted: u64,
    pub skipped_dataless: u64,
    pub errors: u64,
    pub permission_errors: u64,
    pub first_error: Option<(PathBuf, String)>,
    pub elapsed: Duration,
}

impl ScanStats {
    fn error(&mut self, path: &Path, err: &std::io::Error) {
        self.errors += 1;
        if err.kind() == std::io::ErrorKind::PermissionDenied {
            self.permission_errors += 1;
        }
        if self.first_error.is_none() {
            self.first_error = Some((path.to_path_buf(), err.to_string()));
        }
    }
}

/// A folder waiting to be read.
#[derive(Debug)]
struct Frame {
    dir: PathBuf,
    /// Inode of `dir` when it was checked; it is read only if it is still that folder.
    ino: u64,
    /// Directory of the entry whose rule applies inside `dir`.
    root: Arc<PathBuf>,
    /// Normalized key of `dir`, kept only while a path pattern may match below it.
    key: Option<Vec<String>>,
    /// Rules generation the frame was checked against.
    generation: u64,
    /// Whether folders inside `dir` are walked too (false inside a top-level entry).
    recursive: bool,
}

/// State of a walk, so it can stop and continue later.
#[derive(Debug)]
pub struct WalkState {
    dir: PathBuf,
    /// The depth the job asked for. Each frame keeps the depth its rules allow.
    recursive: bool,
    device: u64,
    stack: Vec<Frame>,
    stats: ScanStats,
    follow_ups: Vec<ScanJob>,
}

#[derive(Debug, Default)]
pub struct RunResult {
    pub stats: ScanStats,
    /// More work found by this job: entries nested inside a `Tree` job (the walk
    /// stops at their folders), and folders inside a top-level entry where an outer
    /// watch applies again.
    pub follow_ups: Vec<ScanJob>,
    /// Set when the walk stopped early to make way for other work. Its stats are
    /// reported by the run that finishes the walk.
    pub resume: Option<Box<WalkState>>,
}

/// Where a walk may start: the folder's governing entry and how deep to go.
struct Start {
    root: PathBuf,
    recursive: bool,
    device: u64,
    ino: u64,
    key: Option<Vec<String>>,
}

/// Check, under `rules`, whether the items inside `dir` may be converted.
///
/// A dataless folder passes: `read_dir_checked_keeping` tells it before opening anything,
/// and it is counted then (`skipped_dataless`). Nothing here reads its contents, so
/// this does not rely on the process I/O policy (`--scan-benchmark` runs before it is
/// set).
fn check_start(dir: &Path, rules: &ScanRules, want_recursive: bool) -> Option<Start> {
    let meta = fs::symlink_metadata(dir).ok()?;
    if !meta.file_type().is_dir() {
        return None;
    }
    let entry = rules.governing(dir)?;
    let recursive = match entry.action {
        PathAction::Exclude => return None,
        PathAction::WatchTopLevel => false,
        PathAction::Watch => want_recursive,
    };
    if dir != entry.canonical {
        // Everything between the entry and `dir` must be unprotected too.
        if rules.protect.check(&entry.canonical, dir).is_some() {
            return None;
        }
        // Do not cross into another volume mounted inside a watched folder.
        let root_meta = fs::metadata(&entry.canonical).ok()?;
        if root_meta.dev() != meta.dev() {
            return None;
        }
    }
    let root_key = path_key(&entry.canonical);
    let dir_key = path_key(dir);
    let key = rules
        .protect
        .path_patterns_below(&root_key, &dir_key)
        .then_some(dir_key);
    Some(Start {
        root: entry.canonical.clone(),
        recursive,
        device: meta.dev(),
        ino: meta.ino(),
        key,
    })
}

/// Run one job. Renames go through `rename_checked`, so nothing is overwritten.
pub fn run(job: ScanJob, cell: &RulesCell, opts: ScanOptions, ctl: &dyn WalkControl) -> RunResult {
    let (generation, rules) = cell.snapshot();
    // Entries are compared byte by byte, while a job path may come from config text
    // in another letter case or Unicode form.
    let stored = |p: &Path| stored_path(p).ok();
    match job {
        ScanJob::Resume(state) => walk(*state, cell, opts, ctl),
        ScanJob::Name(p) => {
            let Some(path) = stored(&p) else {
                return RunResult::default();
            };
            RunResult {
                stats: convert_name(&path, &rules, opts),
                ..Default::default()
            }
        }
        ScanJob::Tree(p) => {
            let Some(dir) = stored(&p) else {
                return RunResult::default();
            };
            let nested = nested_jobs(&dir, &rules);
            let mut result = start_walk(dir, true, generation, &rules, cell, opts, ctl);
            result.follow_ups.extend(nested);
            result
        }
        ScanJob::Children(p) => {
            let Some(dir) = stored(&p) else {
                return RunResult::default();
            };
            start_walk(dir, false, generation, &rules, cell, opts, ctl)
        }
    }
}

/// Watch entries strictly inside `dir`, each scanned by its own job. Entries inside
/// another watch entry below `dir` are left to that entry's tree job, which returns
/// them in turn.
fn nested_jobs(dir: &Path, rules: &ScanRules) -> Vec<ScanJob> {
    let inside = |p: &Path, d: &Path| p != d && p.starts_with(d);
    let under_nested_watch = |e: &ActiveEntry| {
        rules.entries.iter().any(|w| {
            w.action == PathAction::Watch
                && inside(&w.canonical, dir)
                && inside(&e.canonical, &w.canonical)
        })
    };
    rules
        .entries
        .iter()
        .filter(|e| inside(&e.canonical, dir) && !under_nested_watch(e))
        .filter_map(job_for_entry)
        .collect()
}

fn start_walk(
    dir: PathBuf,
    recursive: bool,
    generation: u64,
    rules: &ScanRules,
    cell: &RulesCell,
    opts: ScanOptions,
    ctl: &dyn WalkControl,
) -> RunResult {
    let Some(start) = check_start(&dir, rules, recursive) else {
        return RunResult::default();
    };
    let state = WalkState {
        stack: vec![Frame {
            dir: dir.clone(),
            ino: start.ino,
            root: Arc::new(start.root),
            key: start.key,
            generation,
            recursive: start.recursive,
        }],
        dir,
        recursive,
        device: start.device,
        stats: ScanStats::default(),
        follow_ups: Vec::new(),
    };
    walk(state, cell, opts, ctl)
}

/// A child worth a closer look: a folder, or an item whose name has decomposed parts.
struct Candidate {
    name: OsString,
    is_dir: bool,
    /// The composed name, when the name needs converting. A name that is not valid UTF-8
    /// is never renamed (it has no normalization form), but its folder is walked.
    new_name: Option<String>,
}

impl Candidate {
    fn new(item: DirItem) -> Option<Self> {
        if !worth_a_look(&item.name, item.is_dir) {
            return None;
        }
        let new_name = name_to_convert(&item.name).map(|n| NormalizationTarget::NFC.convert(n));
        Some(Candidate {
            name: item.name,
            is_dir: item.is_dir,
            new_name,
        })
    }
}

/// The name as text when it needs converting: it has decomposed parts to compose
/// (`is_composed`). A name that is not valid UTF-8 has no normalization form and
/// never needs it.
fn name_to_convert(name: &OsStr) -> Option<&str> {
    name.to_str().filter(|n| !is_composed(n))
}

/// Whether an item is a [`Candidate`]: a folder, or a name that needs converting.
/// Decided while its folder is read, so other names are never kept.
fn worth_a_look(name: &OsStr, is_dir: bool) -> bool {
    is_dir || name_to_convert(name).is_some()
}

fn walk(
    mut state: WalkState,
    cell: &RulesCell,
    opts: ScanOptions,
    ctl: &dyn WalkControl,
) -> RunResult {
    let started = Instant::now();
    let (mut generation, mut rules) = cell.snapshot();

    while let Some(mut frame) = state.stack.pop() {
        if ctl.should_yield() {
            // Stats stay in the state and are reported when the walk finishes.
            state.stack.push(frame);
            state.stats.elapsed += started.elapsed();
            let follow_ups = std::mem::take(&mut state.follow_ups);
            return RunResult {
                stats: ScanStats::default(),
                follow_ups,
                resume: Some(Box::new(state)),
            };
        }
        if ctl.claimed(&frame.dir) {
            continue;
        }
        if cell.generation() != generation {
            (generation, rules) = cell.snapshot();
        }
        if frame.generation != generation && !recheck(&mut frame, &state, &rules, generation) {
            continue;
        }

        let candidates = match read_candidates(&frame, state.device, &mut state.stats) {
            Some(c) => c,
            None => continue,
        };
        state.stats.dirs += 1;
        #[cfg(test)]
        tests::after_read(&frame.dir);

        let root_key = frame.key.as_ref().map(|_| path_key(&frame.root));
        for c in candidates {
            let child = frame.dir.join(&c.name);
            // Entry folders are never renamed and are scanned by their own jobs.
            if rules.entry_dirs.contains(&child) {
                continue;
            }
            // Matched in the lossy form, as `ProtectRules::check` (and so
            // `should_convert`) sees a name that is not valid UTF-8.
            let lossy = c.name.to_string_lossy();
            if rules.protect.name_match(&lossy).is_some() {
                continue;
            }
            let child_key = match (&frame.key, &root_key) {
                (Some(key), Some(root_key)) => {
                    let mut k = key.clone();
                    k.push(norm(&lossy));
                    if rules.protect.path_match_exact(root_key, &k).is_some() {
                        continue;
                    }
                    rules.protect.path_patterns_below(root_key, &k).then_some(k)
                }
                _ => None,
            };

            let mut path = child;
            // A mount point's name belongs to the volume mounted there: it is neither
            // renamed (also not counted in a dry run) nor walked.
            if c.is_dir
                && c.new_name.is_some()
                && fs::symlink_metadata(&path).is_ok_and(|m| m.dev() != state.device)
            {
                continue;
            }
            let kept = c.new_name.is_some() && c.is_dir && contains_entry(&path, &rules.entries);
            if kept && !opts.dry_run {
                crate::config::note_kept_folder(&path);
            }
            // The checks above may use rules that were replaced while this folder
            // was read, so the current rules have the final say before a rename.
            // Folders pushed below carry the frame's generation and are checked
            // again when they are taken from the stack.
            if let Some(new_name) = &c.new_name
                && !kept
                && allowed_now(&path, cell)
            {
                match convert(&path, new_name, opts, &mut state.stats) {
                    Converted::Renamed(new) => path = new,
                    Converted::Kept => {}
                    Converted::Gone => continue,
                }
            }

            if c.is_dir && !frame.recursive {
                // Inside a top-level entry, an outer watch rule may apply again
                // further down; that folder gets its own walk.
                if rules
                    .governing(&path)
                    .is_some_and(|e| e.action == PathAction::Watch)
                {
                    state.follow_ups.push(ScanJob::Tree(path));
                }
                continue;
            }
            if c.is_dir {
                let ino = match fs::symlink_metadata(&path) {
                    Ok(meta) if meta.dev() != state.device => continue,
                    Ok(meta) if meta.st_flags() & SF_DATALESS != 0 => {
                        state.stats.skipped_dataless += 1;
                        continue;
                    }
                    Ok(meta) if meta.file_type().is_dir() => meta.ino(),
                    Ok(_) => continue,
                    Err(e) => {
                        if !crate::dirread::is_gone(&e) {
                            state.stats.error(&path, &e);
                        }
                        continue;
                    }
                };
                state.stack.push(Frame {
                    dir: path,
                    ino,
                    root: frame.root.clone(),
                    key: child_key,
                    generation: frame.generation,
                    recursive: frame.recursive,
                });
            }
        }
    }

    state.stats.elapsed += started.elapsed();
    RunResult {
        stats: state.stats,
        follow_ups: state.follow_ups,
        resume: None,
    }
}

/// Re-check a frame against new rules. Returns false when the folder is now off
/// limits or is not the folder that was found (it is not adopted: the path may now
/// lead somewhere else).
fn recheck(frame: &mut Frame, state: &WalkState, rules: &ScanRules, generation: u64) -> bool {
    match check_start(&frame.dir, rules, state.recursive) {
        Some(start) if start.device == state.device && start.ino == frame.ino => {
            frame.root = Arc::new(start.root);
            frame.key = start.key;
            frame.generation = generation;
            frame.recursive = start.recursive;
            true
        }
        _ => false,
    }
}

/// Whether the rules in effect right now allow renaming `path`, on the volume of the
/// entry that decides it (one lstat): rules swapped while the folder was read may give
/// it to an entry on another volume, which does not reach in here. The walk's own
/// device check runs only when a frame is taken from the stack.
///
/// When an entry folder is replaced by one on another volume, its `dev` in the rules
/// is updated only by the watcher's revalidation (every 5 s): until then renames
/// below it pause here, and the rescan that follows catches up.
fn allowed_now(path: &Path, cell: &RulesCell) -> bool {
    let (_, rules) = cell.snapshot();
    crate::config::should_convert_on_disk(path, &rules.entries, &rules.protect)
}

/// Read a folder, keeping only folders and items whose names need conversion as it
/// is read (a folder of many composed names holds none of them); every item still counts
/// in `stats.entries`. The folder is read only if it is still the one the frame was
/// checked against.
fn read_candidates(frame: &Frame, device: u64, stats: &mut ScanStats) -> Option<Vec<Candidate>> {
    let mut seen = 0u64;
    let read = read_dir_checked_keeping(&frame.dir, device, frame.ino, |name, is_dir| {
        seen += 1;
        worth_a_look(name, is_dir)
    });
    let items = match read {
        Ok(DirRead::Items(items)) => items,
        Ok(DirRead::Changed) => return None,
        Ok(DirRead::Dataless) => {
            stats.skipped_dataless += 1;
            return None;
        }
        Err(e) => {
            stats.error(&frame.dir, &e);
            return None;
        }
    };
    stats.entries += seen;
    Some(items.into_iter().filter_map(Candidate::new).collect())
}

enum Converted {
    Renamed(PathBuf),
    Kept,
    Gone,
}

fn convert(path: &Path, new_name: &str, opts: ScanOptions, stats: &mut ScanStats) -> Converted {
    if opts.dry_run {
        stats.converted += 1;
        return Converted::Kept;
    }
    match rename_checked(path, new_name) {
        RenameOutcome::Renamed(new) => {
            stats.converted += 1;
            info!("NFD→NFC: {}", abbreviate_home_path(&new));
            Converted::Renamed(new)
        }
        RenameOutcome::Skipped(_) => Converted::Kept,
        RenameOutcome::Gone => Converted::Gone,
        RenameOutcome::Failed(e) => {
            stats.error(path, &e);
            Converted::Kept
        }
    }
}

/// Convert a single item's own name if the rules allow it.
fn convert_name(path: &Path, rules: &ScanRules, opts: ScanOptions) -> ScanStats {
    let mut stats = ScanStats::default();
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return stats;
    };
    if is_composed(name) {
        return stats;
    }
    if crate::config::should_convert_on_disk(path, &rules.entries, &rules.protect) {
        convert(
            path,
            &NormalizationTarget::NFC.convert(name),
            opts,
            &mut stats,
        );
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PathAction::{Exclude, Watch, WatchTopLevel};
    use crate::protect::ProtectPattern;
    use std::fs::File;
    use tempfile::TempDir;
    use unicode_normalization::UnicodeNormalization;

    fn nfd(s: &str) -> String {
        s.nfd().collect()
    }

    type Hook = Box<dyn FnOnce(&Path)>;
    thread_local! {
        static AFTER_READ: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
    }

    /// Called by the walker right after it reads a folder; runs the hook set by
    /// [`on_first_read`] once.
    pub(super) fn after_read(dir: &Path) {
        if let Some(hook) = AFTER_READ.with(|h| h.borrow_mut().take()) {
            hook(dir);
        }
    }

    fn on_first_read(hook: impl FnOnce(&Path) + 'static) {
        AFTER_READ.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
    }

    struct YieldOnce(std::cell::Cell<bool>);
    impl YieldOnce {
        fn new() -> Self {
            Self(std::cell::Cell::new(false))
        }
    }
    impl WalkControl for YieldOnce {
        fn should_yield(&self) -> bool {
            !self.0.replace(true)
        }
    }

    fn entries(list: &[(&Path, PathAction)]) -> Vec<ActiveEntry> {
        list.iter()
            .map(|(p, a)| ActiveEntry {
                canonical: p.to_path_buf(),
                action: *a,
                dev: fs::metadata(p).map(|m| m.dev()).unwrap_or(0),
            })
            .collect()
    }

    fn protect(patterns: &[&str]) -> ProtectRules {
        let ps: Vec<ProtectPattern> = patterns.iter().map(|p| ProtectPattern::new(p)).collect();
        ProtectRules::new(&ps)
    }

    #[test]
    fn rules_swapped_while_reading_a_folder() {
        let (_t, root) = temp_root();
        touch(&root, &nfd("보호.prot"));
        let keep = mkdir(&root.join("sub").join("keep"));
        touch(&keep, &nfd("지킴.txt"));
        let ex = mkdir(&root.join(nfd("제외")));
        touch(&ex, &nfd("안.txt"));
        touch(&root, &nfd("일반.txt"));
        touch(&root.join("sub"), &nfd("하위.txt"));
        let cell = Arc::new(rules(&[(&root, Watch)], &[]));

        // New rules arrive right after the root folder is read.
        let swap = cell.clone();
        let (root2, keep2, ex2) = (root.clone(), keep.clone(), ex.clone());
        on_first_read(move |_| {
            let keep_pattern = keep2.display().to_string();
            swap.replace(ScanRules::from_parts(
                entries(&[(&root2, Watch), (&ex2, Exclude)]),
                protect(&["*.prot", keep_pattern.as_str()]),
            ));
        });
        run_all(ScanJob::Tree(root.clone()), &cell, ScanOptions::default());

        // Left as NFD: the name pattern, the path pattern below the folder, and the
        // new exclude with its own name. Everything else is converted.
        let mut left = nfd_names(&root);
        left.sort();
        let mut expected = vec![
            nfd("보호.prot"),
            format!("sub/keep/{}", nfd("지킴.txt")),
            nfd("제외"),
            format!("{}/{}", nfd("제외"), nfd("안.txt")),
        ];
        expected.sort();
        assert_eq!(left, expected);
    }

    /// Rules swapped while a folder is read may give its items to an outer entry on
    /// another volume, which does not reach in here: nothing is renamed.
    #[test]
    fn rules_swapped_to_an_entry_on_another_volume() {
        let (_t, root) = temp_root();
        let inner = mkdir(&root.join("inner"));
        touch(&inner, &nfd("안.txt"));
        let cell = Arc::new(rules(&[(&inner, Watch)], &[]));
        let (swap, root2) = (cell.clone(), root.clone());
        on_first_read(move |_| {
            let mut outer = entries(&[(&root2, Watch)]);
            // On another volume, as far as the rules know.
            outer[0].dev += 1;
            swap.replace(ScanRules::from_parts(outer, ProtectRules::empty()));
        });
        run_all(ScanJob::Tree(inner.clone()), &cell, ScanOptions::default());
        assert_eq!(nfd_names(&inner), vec![nfd("안.txt")]);
    }

    #[test]
    fn job_paths_are_matched_in_their_stored_form() {
        // Jobs may name a folder as typed in the config (other case, other Unicode
        // form); entries hold the stored form.
        let (_t, root) = temp_root();
        let ex = mkdir(&root.join("ex"));
        touch(&ex, &nfd("안.txt"));
        let korean = mkdir(&root.join(nfd("제외")));
        touch(&korean, &nfd("안.txt"));
        let cell = rules(&[(&root, Watch), (&ex, Exclude), (&korean, Exclude)], &[]);
        for job in [
            ScanJob::Tree(root.join("EX")),
            ScanJob::Tree(root.join("제외")),
            ScanJob::Name(root.join("제외")),
            ScanJob::Children(root.join("Ex")),
        ] {
            run_all(job, &cell, ScanOptions::default());
        }
        let mut left = nfd_names(&root);
        left.sort();
        let k = nfd("제외");
        let mut expected = vec![
            format!("ex/{}", nfd("안.txt")),
            format!("{k}/{}", nfd("안.txt")),
            k,
        ];
        expected.sort();
        assert_eq!(left, expected);
    }

    #[test]
    fn watch_to_top_level_while_paused() {
        let (_t, root) = temp_root();
        touch(&mkdir(&root.join("a")), &nfd("깊은.txt"));
        touch(&root, &nfd("위.txt"));
        let cell = rules(&[(&root, Watch)], &[]);
        let first = run(
            ScanJob::Tree(root.clone()),
            &cell,
            ScanOptions::default(),
            &YieldOnce::new(),
        );
        cell.replace(ScanRules::from_parts(
            entries(&[(&root, WatchTopLevel)]),
            ProtectRules::empty(),
        ));
        run(
            ScanJob::Resume(first.resume.expect("walk yields")),
            &cell,
            ScanOptions::default(),
            &NoControl,
        );
        // A top-level entry does not reach deeper.
        assert_eq!(nfd_names(&root), vec![format!("a/{}", nfd("깊은.txt"))]);
    }

    #[test]
    fn top_level_to_watch_while_paused() {
        let (_t, root) = temp_root();
        touch(&mkdir(&root.join("a")), &nfd("깊은.txt"));
        let cell = rules(&[(&root, WatchTopLevel)], &[]);
        let first = run(
            ScanJob::Tree(root.clone()),
            &cell,
            ScanOptions::default(),
            &YieldOnce::new(),
        );
        cell.replace(ScanRules::from_parts(
            entries(&[(&root, Watch)]),
            ProtectRules::empty(),
        ));
        run(
            ScanJob::Resume(first.resume.expect("walk yields")),
            &cell,
            ScanOptions::default(),
            &NoControl,
        );
        // The tree job goes deep again.
        assert!(nfd_names(&root).is_empty());
    }

    /// Canonical temp root (`/var` is a symlink to `/private/var`).
    fn temp_root() -> (TempDir, PathBuf) {
        let t = TempDir::new().unwrap();
        let root = fs::canonicalize(t.path()).unwrap();
        (t, root)
    }

    fn mkdir(p: &Path) -> PathBuf {
        fs::create_dir_all(p).unwrap();
        p.to_path_buf()
    }

    fn touch(dir: &Path, name: &str) -> PathBuf {
        let p = dir.join(name);
        File::create(&p).unwrap();
        p
    }

    fn rules(list: &[(&Path, PathAction)], patterns: &[&str]) -> RulesCell {
        RulesCell::new(ScanRules::from_parts(entries(list), protect(patterns)))
    }

    /// Run a job and all its follow-ups to completion.
    fn run_all(job: ScanJob, cell: &RulesCell, opts: ScanOptions) -> ScanStats {
        let mut total = ScanStats::default();
        let mut queue = vec![job];
        while let Some(job) = queue.pop() {
            let r = run(job, cell, opts, &NoControl);
            total.converted += r.stats.converted;
            total.entries += r.stats.entries;
            total.dirs += r.stats.dirs;
            queue.extend(r.follow_ups);
        }
        total
    }

    fn nfd_names(dir: &Path) -> Vec<String> {
        let mut out = Vec::new();
        for e in fs::read_dir(dir).unwrap().filter_map(|e| e.ok()) {
            let name = e.file_name().to_string_lossy().to_string();
            if !is_composed(&name) {
                out.push(e.path().strip_prefix(dir).unwrap().display().to_string());
            }
            if e.file_type().unwrap().is_dir() {
                for n in nfd_names(&e.path()) {
                    out.push(format!("{name}/{n}"));
                }
            }
        }
        out
    }

    /// Yields on the `n`-th check, i.e. right before the `n`-th folder is read.
    struct YieldAt(std::cell::Cell<u32>, u32);
    impl WalkControl for YieldAt {
        fn should_yield(&self) -> bool {
            let calls = self.0.get() + 1;
            self.0.set(calls);
            calls == self.1
        }
    }

    /// Walk `root`, pause right before the `n`-th folder is read, run `between`,
    /// then finish the walk.
    fn walk_paused_at(root: &Path, cell: &RulesCell, n: u32, between: impl FnOnce()) {
        let first = run(
            ScanJob::Tree(root.to_path_buf()),
            cell,
            ScanOptions::default(),
            &YieldAt(std::cell::Cell::new(0), n),
        );
        between();
        run(
            ScanJob::Resume(first.resume.expect("walk yields")),
            cell,
            ScanOptions::default(),
            &NoControl,
        );
    }

    #[test]
    fn paused_walk_reads_pushed_folders() {
        let (_t, root) = temp_root();
        touch(&mkdir(&root.join("a").join("b")), &nfd("안.txt"));
        let cell = rules(&[(&root, Watch)], &[]);
        walk_paused_at(&root, &cell, 3, || {});
        assert!(nfd_names(&root).is_empty());
    }

    #[test]
    fn folder_replaced_by_symlink_while_paused_is_not_read() {
        let (_t, root) = temp_root();
        let (_o, outside) = temp_root();
        touch(&outside, &nfd("밖.txt"));
        mkdir(&root.join("a"));
        let cell = rules(&[(&root, Watch)], &[]);
        walk_paused_at(&root, &cell, 2, || {
            fs::remove_dir(root.join("a")).unwrap();
            std::os::unix::fs::symlink(&outside, root.join("a")).unwrap();
        });
        assert_eq!(nfd_names(&outside), vec![nfd("밖.txt")]);
    }

    #[test]
    fn folder_moved_out_and_linked_back_while_paused_is_not_read() {
        let (_t, root) = temp_root();
        let (_o, outside) = temp_root();
        touch(&mkdir(&root.join("a")), &nfd("밖.txt"));
        let cell = rules(&[(&root, Watch)], &[]);
        // Same folder (same inode) at the end of the link, but it is no longer
        // inside the watched folder.
        walk_paused_at(&root, &cell, 2, || {
            fs::rename(root.join("a"), outside.join("a")).unwrap();
            std::os::unix::fs::symlink(outside.join("a"), root.join("a")).unwrap();
        });
        assert_eq!(nfd_names(&outside), vec![format!("a/{}", nfd("밖.txt"))]);
    }

    #[test]
    fn parent_moved_out_and_linked_back_while_paused_is_not_read() {
        let (_t, root) = temp_root();
        let (_o, outside) = temp_root();
        touch(&mkdir(&root.join("a").join("b")), &nfd("밖.txt"));
        let cell = rules(&[(&root, Watch)], &[]);
        // Paused after `a` is read, before `a/b`: `a` becomes a symlink.
        walk_paused_at(&root, &cell, 3, || {
            fs::rename(root.join("a"), outside.join("a")).unwrap();
            std::os::unix::fs::symlink(outside.join("a"), root.join("a")).unwrap();
        });
        assert_eq!(nfd_names(&outside), vec![format!("a/b/{}", nfd("밖.txt"))]);
    }

    /// A folder replaced by a symlink after it was read, while its items are being
    /// renamed: the renames do not follow the link.
    #[test]
    fn folder_swapped_after_reading_is_not_followed_by_renames() {
        let (_t, root) = temp_root();
        let (_o, outside) = temp_root();
        let a = mkdir(&root.join("a"));
        touch(&a, &nfd("안.txt"));
        let cell = rules(&[(&a, Watch)], &[]);
        let (a2, moved) = (a.clone(), outside.join("a"));
        on_first_read(move |_| {
            fs::rename(&a2, &moved).unwrap();
            std::os::unix::fs::symlink(&moved, &a2).unwrap();
        });
        run_all(ScanJob::Tree(a.clone()), &cell, ScanOptions::default());
        assert_eq!(nfd_names(&outside), vec![format!("a/{}", nfd("안.txt"))]);
    }

    #[test]
    fn protected_folder_swapped_in_while_paused_is_not_read() {
        let (_t, root) = temp_root();
        let keep = mkdir(&root.join("Keep.app"));
        touch(&keep, &nfd("앱.txt"));
        mkdir(&root.join("a"));
        let cell = rules(&[(&root, Watch)], &["*.app"]);
        walk_paused_at(&root, &cell, 2, || {
            fs::remove_dir(root.join("a")).unwrap();
            std::os::unix::fs::symlink(&keep, root.join("a")).unwrap();
        });
        assert_eq!(nfd_names(&keep), vec![nfd("앱.txt")]);
    }

    #[test]
    fn converts_tree_and_descends_into_renamed_folders() {
        let (_t, root) = temp_root();
        let sub = mkdir(&root.join(nfd("서브")));
        touch(&sub, &nfd("파일.txt"));
        touch(&root, "ascii.txt");
        let cell = rules(&[(&root, Watch)], &[]);

        let stats = run_all(ScanJob::Tree(root.clone()), &cell, ScanOptions::default());
        assert_eq!(stats.converted, 2);
        assert!(nfd_names(&root).is_empty());
    }

    #[test]
    fn dry_run_renames_nothing() {
        let (_t, root) = temp_root();
        touch(&root, &nfd("한글.txt"));
        let cell = rules(&[(&root, Watch)], &[]);
        let stats = run_all(
            ScanJob::Tree(root.clone()),
            &cell,
            ScanOptions { dry_run: true },
        );
        assert_eq!(stats.converted, 1);
        assert_eq!(nfd_names(&root).len(), 1);
    }

    /// A tree job returns the entries nested in it, but not those inside another
    /// nested watch entry (that entry's job returns them).
    #[test]
    fn nested_jobs_stop_at_nested_watch_entries() {
        let w = Path::new("/w");
        let cell = rules(
            &[
                (w, Watch),
                (&w.join("a"), Watch),
                (&w.join("a/b"), Watch),
                (&w.join("ex"), Exclude),
                (&w.join("ex/w"), Watch),
                (&w.join("top"), WatchTopLevel),
                (&w.join("top/x/w"), Watch),
            ],
            &[],
        );
        let (_, r) = cell.snapshot();
        let dirs = |dir: &str| -> Vec<String> {
            let mut v: Vec<String> = nested_jobs(Path::new(dir), &r)
                .iter()
                .map(|j| {
                    format!(
                        "{}{}",
                        if j.is_tree() { "T" } else { "C" },
                        j.dir().display()
                    )
                })
                .collect();
            v.sort();
            v
        };
        assert_eq!(dirs("/w"), ["C/w/top", "T/w/a", "T/w/ex/w", "T/w/top/x/w"]);
        assert_eq!(dirs("/w/a"), ["T/w/a/b"]);
    }

    #[test]
    fn respects_nested_entries() {
        // root (watch)
        //   ex/ (exclude)          → untouched, but ex/w (watch) inside it is converted
        //   top/ (top level)       → only direct items
        let (_t, root) = temp_root();
        let ex = mkdir(&root.join("ex"));
        touch(&ex, &nfd("제외.txt"));
        let ex_w = mkdir(&ex.join("w"));
        touch(&ex_w, &nfd("다시.txt"));
        let top = mkdir(&root.join("top"));
        touch(&top, &nfd("위.txt"));
        let deep = mkdir(&top.join(nfd("깊은")));
        touch(&deep, &nfd("아래.txt"));
        let cell = rules(
            &[
                (&root, Watch),
                (&ex, Exclude),
                (&ex_w, Watch),
                (&top, WatchTopLevel),
            ],
            &[],
        );

        run_all(ScanJob::Tree(root.clone()), &cell, ScanOptions::default());
        let mut left = nfd_names(&root);
        left.sort();
        // Excluded file stays; below a top-level entry the outer watch applies again.
        assert_eq!(left, vec![format!("ex/{}", nfd("제외.txt"))]);
    }

    #[test]
    fn keeps_folders_that_contain_entries() {
        let (_t, root) = temp_root();
        let proj = mkdir(&root.join(nfd("프로젝트")));
        let archive = mkdir(&proj.join("archive"));
        touch(&archive, &nfd("보관.txt"));
        touch(&proj, &nfd("문서.txt"));
        let cell = rules(&[(&root, Watch), (&archive, Exclude)], &[]);

        run_all(ScanJob::Tree(root.clone()), &cell, ScanOptions::default());
        let mut left = nfd_names(&root);
        left.sort();
        // The folder holding the exclude keeps its name, so the exclude still matches.
        let p = nfd("프로젝트");
        let mut expected = vec![format!("{p}/archive/{}", nfd("보관.txt")), p];
        expected.sort();
        assert_eq!(left, expected);
    }

    #[test]
    fn skips_protected_names_and_paths() {
        let (_t, root) = temp_root();
        let app = mkdir(&root.join("Foo.app"));
        touch(&app, &nfd("앱.txt"));
        let hidden = mkdir(&root.join(".git"));
        touch(&hidden, &nfd("숨김"));
        let keep = mkdir(&root.join("a").join("keep"));
        touch(&keep, &nfd("보호.txt"));
        touch(&root.join("a"), &nfd("일반.txt"));
        let keep_pattern = keep.display().to_string();
        let cell = rules(&[(&root, Watch)], &["*.app", ".*", keep_pattern.as_str()]);

        run_all(ScanJob::Tree(root.clone()), &cell, ScanOptions::default());
        assert_eq!(nfd_names(&root).len(), 3);
        assert!(!nfd_names(&root.join("a")).contains(&nfd("일반.txt")));
    }

    #[test]
    fn job_inside_protected_folder_does_nothing() {
        let (_t, root) = temp_root();
        let inner = mkdir(&root.join(".cache").join("x"));
        touch(&inner, &nfd("캐시"));
        let cell = rules(&[(&root, Watch)], &[".*"]);
        let stats = run_all(ScanJob::Tree(inner.clone()), &cell, ScanOptions::default());
        assert_eq!(stats.converted, 0);
    }

    #[test]
    fn does_not_follow_symlinks() {
        let (_t, root) = temp_root();
        let (_t2, outside) = temp_root();
        touch(&outside, &nfd("바깥.txt"));
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        let cell = rules(&[(&root, Watch)], &[]);
        run_all(ScanJob::Tree(root.clone()), &cell, ScanOptions::default());
        assert_eq!(nfd_names(&outside).len(), 1);
    }

    #[test]
    fn name_job_converts_one_item() {
        let (_t, root) = temp_root();
        let dir = mkdir(&root.join(nfd("폴더")));
        touch(&dir, &nfd("안.txt"));
        let cell = rules(&[(&root, Watch)], &[]);
        let stats = run_all(ScanJob::Name(dir.clone()), &cell, ScanOptions::default());
        assert_eq!(stats.converted, 1);
        // Only the name; the contents are left for a tree job.
        assert_eq!(nfd_names(&root).len(), 1);
    }

    #[test]
    fn yields_and_resumes() {
        let (_t, root) = temp_root();
        for i in 0..3 {
            let d = mkdir(&root.join(format!("d{i}")));
            touch(&d, &nfd("한글.txt"));
        }
        let cell = rules(&[(&root, Watch)], &[]);
        let ctl = YieldOnce::new();
        let first = run(
            ScanJob::Tree(root.clone()),
            &cell,
            ScanOptions::default(),
            &ctl,
        );
        let resume = first.resume.expect("walk yields");
        assert_eq!(nfd_names(&root).len(), 3);
        let rest = run(
            ScanJob::Resume(resume),
            &cell,
            ScanOptions::default(),
            &NoControl,
        );
        assert_eq!(rest.stats.converted, 3);
        assert!(nfd_names(&root).is_empty());
    }

    #[test]
    fn new_rules_apply_to_a_running_walk() {
        let (_t, root) = temp_root();
        let later = mkdir(&root.join("later"));
        touch(&later, &nfd("나중.txt"));
        let cell = rules(&[(&root, Watch)], &[]);

        // Excluding `later` while the walk is paused keeps it untouched.
        let first = run(
            ScanJob::Tree(root.clone()),
            &cell,
            ScanOptions::default(),
            &YieldOnce::new(),
        );
        cell.replace(ScanRules::from_parts(
            entries(&[(&root, Watch), (&later, Exclude)]),
            ProtectRules::empty(),
        ));
        run(
            ScanJob::Resume(first.resume.unwrap()),
            &cell,
            ScanOptions::default(),
            &NoControl,
        );
        assert_eq!(nfd_names(&later).len(), 1);
    }

    #[test]
    fn fingerprint_tracks_inodes_actions_and_patterns() {
        let entry = |p: &str, a| ActiveEntry {
            canonical: PathBuf::from(p),
            action: a,
            dev: 0,
        };
        let base = rules_fingerprint(&[(entry("/w", Watch), 1)], &protect(&["*.app"]));
        assert_eq!(
            base,
            rules_fingerprint(&[(entry("/w", Watch), 1)], &protect(&["*.APP"]))
        );
        assert_ne!(
            base,
            rules_fingerprint(&[(entry("/w", Watch), 2)], &protect(&["*.app"]))
        );
        assert_ne!(
            base,
            rules_fingerprint(&[(entry("/w", WatchTopLevel), 1)], &protect(&["*.app"]))
        );
        assert_ne!(
            base,
            rules_fingerprint(&[(entry("/w", Watch), 1)], &protect(&[".*"]))
        );
    }

    #[test]
    fn claimed_folders_are_skipped() {
        let (_t, root) = temp_root();
        let claimed = mkdir(&root.join("claimed"));
        touch(&claimed, &nfd("다른작업.txt"));
        let cell = rules(&[(&root, Watch)], &[]);
        struct Claim(PathBuf);
        impl WalkControl for Claim {
            fn claimed(&self, dir: &Path) -> bool {
                dir.starts_with(&self.0)
            }
        }
        run(
            ScanJob::Tree(root.clone()),
            &cell,
            ScanOptions::default(),
            &Claim(claimed.clone()),
        );
        assert_eq!(nfd_names(&claimed).len(), 1);
    }

    /// A name that is not valid UTF-8 is never renamed, but its folder is walked.
    /// (APFS refuses such names, so this is checked without a real folder.)
    #[test]
    fn non_utf8_names_are_walked_not_renamed() {
        use std::os::unix::ffi::OsStringExt;
        let item = |name: &[u8], is_dir| DirItem {
            name: OsString::from_vec(name.to_vec()),
            is_dir,
        };
        let dir = Candidate::new(item(b"bad\xff", true)).expect("folders are walked");
        assert!(dir.new_name.is_none());
        assert!(Candidate::new(item(b"bad\xff", false)).is_none());
        assert!(Candidate::new(item(b"ascii.txt", false)).is_none());
        let nfd_item = item(nfd("한글").as_bytes(), false);
        assert_eq!(
            Candidate::new(nfd_item).unwrap().new_name.as_deref(),
            Some("한글")
        );
        // The same decision is made while a folder is read.
        let bad = OsString::from_vec(b"bad\xff".to_vec());
        assert!(worth_a_look(&bad, true));
        assert!(!worth_a_look(&bad, false));
        assert!(!worth_a_look(OsStr::new("ascii.txt"), false));
        assert!(!worth_a_look(OsStr::new("한글"), false));
        assert!(worth_a_look(OsStr::new(&nfd("한글")), false));
    }

    /// Names left out while a folder is read still count as items read.
    #[test]
    fn entries_count_every_item_read() {
        let (_t, root) = temp_root();
        for name in ["a.txt", "b.txt", "c.txt"] {
            touch(&root, name);
        }
        touch(&root, &nfd("한글.txt"));
        let sub = mkdir(&root.join("sub"));
        touch(&sub, "d.txt");
        touch(&sub, "e.txt");
        let cell = rules(&[(&root, Watch)], &[]);
        let stats = run_all(
            ScanJob::Tree(root.clone()),
            &cell,
            ScanOptions { dry_run: true },
        );
        assert_eq!(stats.entries, 7);
        assert_eq!(stats.dirs, 2);
        assert_eq!(stats.converted, 1);
    }

    /// The walk matches a name that is not valid UTF-8 the way `ProtectRules::check`
    /// does (lossy), so both agree on what is protected.
    #[test]
    fn non_utf8_names_match_protect_patterns_like_check() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let rules = protect(&["*.app"]);
        let root = Path::new("/w");
        for name in [&b"x\xff.app"[..], b"x\xff.txt"] {
            let name = OsStr::from_bytes(name);
            assert_eq!(
                rules.name_match(&name.to_string_lossy()).is_some(),
                rules.check(root, &root.join(name)).is_some(),
                "{name:?}"
            );
        }
        assert!(
            rules
                .name_match(&OsStr::from_bytes(b"x\xff.app").to_string_lossy())
                .is_some()
        );
    }

    /// A walk and a name job leave a name with only compatibility ideographs as it
    /// is and compose the decomposed parts of another, keeping its ideograph.
    #[test]
    fn compatibility_ideographs_are_kept() {
        let (_t, root) = temp_root();
        let only = "\u{FA19}社.txt";
        touch(&root, only);
        touch(&root, &format!("{}\u{FA19}.txt", nfd("한글")));
        let sub = mkdir(&root.join("sub"));
        touch(&sub, &format!("{}\u{FA19}", nfd("이름")));
        let only_named = touch(&sub, "\u{FA10}本");
        let cell = rules(&[(&root, Watch)], &[]);

        let stats = run_all(ScanJob::Tree(root.clone()), &cell, ScanOptions::default());
        assert_eq!(stats.converted, 2);
        let mut names: Vec<String> = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        let mut expected = vec![only.to_string(), "sub".into(), "한글\u{FA19}.txt".into()];
        expected.sort();
        assert_eq!(names, expected);
        // Every name is composed now (`nfd_names` judges by `is_composed`).
        assert!(nfd_names(&root).is_empty());

        // A name job on a name with nothing to compose does nothing.
        let r = run(
            ScanJob::Name(only_named.clone()),
            &cell,
            ScanOptions::default(),
            &NoControl,
        );
        assert_eq!(r.stats.converted, 0);
        let listed: Vec<String> = fs::read_dir(&sub)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(listed.contains(&"\u{FA10}本".to_string()), "{listed:?}");
        assert!(listed.contains(&"이름\u{FA19}".to_string()), "{listed:?}");
    }
}
