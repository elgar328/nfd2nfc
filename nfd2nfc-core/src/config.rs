use crate::constants::CONFIG_PATH;
use crate::protect::{self, ProtectPattern, ProtectRules};
use crate::utils::{expand_tilde, prefer_firmlink_path};
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex};
use thiserror::Error;

mod versions;

pub use versions::CURRENT_VERSION;

// === Public types ===

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PathAction {
    /// Watch this directory and everything below it.
    Watch,
    /// Watch only the direct children of this directory.
    WatchTopLevel,
    /// Exclude this directory (including its own name) and everything below it.
    Exclude,
}

impl PathAction {
    /// Label for display.
    pub fn as_str(&self) -> &'static str {
        match self {
            PathAction::Watch => "Watch",
            PathAction::WatchTopLevel => "Watch (top level)",
            PathAction::Exclude => "Exclude",
        }
    }

    /// Value used in config.toml and the CLI.
    pub fn config_str(&self) -> &'static str {
        match self {
            PathAction::Watch => "watch",
            PathAction::WatchTopLevel => "watch_top_level",
            PathAction::Exclude => "exclude",
        }
    }

    pub fn from_config_str(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "watch" => Some(PathAction::Watch),
            "watch_top_level" => Some(PathAction::WatchTopLevel),
            "exclude" => Some(PathAction::Exclude),
            _ => None,
        }
    }

    pub fn cycle(&self) -> Self {
        match self {
            PathAction::Watch => PathAction::WatchTopLevel,
            PathAction::WatchTopLevel => PathAction::Exclude,
            PathAction::Exclude => PathAction::Watch,
        }
    }

    pub fn is_watch(&self) -> bool {
        matches!(self, PathAction::Watch | PathAction::WatchTopLevel)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathStatus {
    Active,
    NotFound,
    NotADirectory,
    PermissionDenied,
    /// Already covered by the entry at this index.
    Redundant(usize),
    /// Same path as the entry at this index.
    Duplicate(usize),
}

impl PathStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            PathStatus::Active => "Active",
            PathStatus::NotFound => "Not found",
            PathStatus::NotADirectory => "Not a dir",
            PathStatus::PermissionDenied => "No access",
            PathStatus::Redundant(_) => "Redundant",
            PathStatus::Duplicate(_) => "Duplicate",
        }
    }

    pub fn symbol(&self) -> &'static str {
        match self {
            PathStatus::Active => "✓",
            PathStatus::Redundant(_) | PathStatus::Duplicate(_) => "~",
            PathStatus::NotFound | PathStatus::NotADirectory | PathStatus::PermissionDenied => "✗",
        }
    }
}

#[derive(Debug, Clone)]
pub struct PathEntry {
    pub raw: String,
    pub action: PathAction,
    pub canonical: Option<PathBuf>,
    /// Device (`st_dev`) of the canonical folder; `None` exactly when `canonical` is
    /// `None`.
    pub dev: Option<u64>,
    pub status: PathStatus,
    /// Index of the less specific entry whose rule this entry changes.
    pub overrides: Option<usize>,
    /// Index of the watch entry this one lies in while it is on another volume: the
    /// outer entry does not reach into it, so this one stays Active as its own root.
    pub other_volume_in: Option<usize>,
    /// For an exclude entry without a canonical path (its folder does not exist, or
    /// cannot be used): the absolute path it stands for, resolved as far as it exists.
    /// It still applies as a path rule ([`Config::watch_protect_rules`]).
    pub missing_path: Option<PathBuf>,
}

impl PathEntry {
    /// Create a new PathEntry from a PathBuf, running validate_path automatically.
    pub fn new(path: PathBuf, action: PathAction) -> Self {
        Self::from_raw(path.to_string_lossy().to_string(), action)
    }

    fn from_raw(raw: String, action: PathAction) -> Self {
        let mut entry = Self::unvalidated(raw, action);
        entry.revalidate();
        entry
    }

    /// An entry not checked against the file system yet; [`Self::revalidate`] (or
    /// [`Config::refresh_statuses`]) must follow before it is used.
    fn unvalidated(raw: String, action: PathAction) -> Self {
        Self {
            raw,
            action,
            canonical: None,
            dev: None,
            status: PathStatus::NotFound,
            overrides: None,
            other_volume_in: None,
            missing_path: None,
        }
    }

    /// Check the path against the file system again. Statuses that depend on other
    /// entries are reset; [`compute_statuses`] sets them.
    fn revalidate(&mut self) {
        let Validated {
            canonical,
            status,
            dev,
        } = validate_path(&self.raw);
        self.missing_path = if self.action == PathAction::Exclude {
            missing_path(&self.raw, canonical.as_deref())
        } else {
            None
        };
        self.canonical = canonical;
        self.dev = dev;
        self.status = status;
        self.overrides = None;
        self.other_volume_in = None;
    }
}

/// See [`PathEntry::missing_path`]. Relative paths stand for nothing.
fn missing_path(raw: &str, canonical: Option<&Path>) -> Option<PathBuf> {
    if canonical.is_some() {
        return None;
    }
    let expanded = expand_tilde(raw);
    expanded
        .is_absolute()
        .then(|| protect::resolve_path(&expanded).0)
}

/// Active entry summary for watcher event filtering.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ActiveEntry {
    pub canonical: PathBuf,
    pub action: PathAction,
    /// Device of the folder: the entry does not reach into other volumes.
    pub dev: u64,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub paths: Vec<PathEntry>,
    pub protect: Vec<ProtectPattern>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            protect: protect::default_patterns(),
        }
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Parse error: {0}")]
    Parse(#[from] toml::de::Error),

    #[error(
        "config_version {0} is newer than this version of nfd2nfc supports ({CURRENT_VERSION})"
    )]
    TooNew(u64),

    #[error("config_version {0} is not supported")]
    UnsupportedVersion(u32),

    #[error("config_version must be a whole number, found {0}")]
    InvalidVersion(String),
}

impl ConfigError {
    /// Short text for an error from loading the file (every caller passes a load
    /// error, so `Io` means it could not be read).
    pub fn user_message(&self) -> &'static str {
        match self {
            ConfigError::Io(_) => "Failed to read config file",
            ConfigError::Parse(_) => "Config file format is invalid",
            ConfigError::TooNew(_) => "Config file was written by a newer version of nfd2nfc",
            ConfigError::UnsupportedVersion(_) => "Config file version is not supported",
            ConfigError::InvalidVersion(_) => "Config file version is invalid",
        }
    }

    /// `"<user message> (<details>)"` on one line: how a load error is shown, e.g. when
    /// a conversion is refused (see `load_protect_rules`) in the CLI and the TUI.
    pub fn describe(&self) -> String {
        match self {
            // toml's own text quotes the offending line under a caret: keep only where
            // the error is and what it is.
            ConfigError::Parse(e) => {
                let display = e.to_string();
                let at = display
                    .lines()
                    .next()
                    .and_then(|l| l.strip_prefix("TOML parse error at "));
                let message = e
                    .message()
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
                    .join("; ");
                match at {
                    Some(at) => format!("{} (Parse error at {at}: {message})", self.user_message()),
                    None => format!("{} (Parse error: {message})", self.user_message()),
                }
            }
            _ => format!("{} ({self})", self.user_message()),
        }
    }
}

// === Path validation and statuses ===

/// Map an IO error to the corresponding PathStatus.
fn io_error_to_status(e: &std::io::Error) -> PathStatus {
    match e.kind() {
        std::io::ErrorKind::PermissionDenied => PathStatus::PermissionDenied,
        _ => PathStatus::NotFound,
    }
}

/// Result of [`validate_path`].
pub(crate) struct Validated {
    /// The canonical folder, if the path leads to one.
    pub canonical: Option<PathBuf>,
    pub status: PathStatus,
    /// Device of `canonical`.
    pub dev: Option<u64>,
}

impl Validated {
    fn failed(status: PathStatus) -> Self {
        Self {
            canonical: None,
            status,
            dev: None,
        }
    }
}

/// Validate a single path string.
/// A relative path (or empty text) is Not found: it would depend on the current
/// directory of whichever process reads the config.
pub(crate) fn validate_path(path_str: &str) -> Validated {
    use std::os::unix::fs::MetadataExt;
    let expanded = expand_tilde(path_str);
    if !expanded.is_absolute() {
        return Validated::failed(PathStatus::NotFound);
    }
    let canonical = match fs::canonicalize(&expanded) {
        Ok(p) => prefer_firmlink_path(p),
        Err(e) => return Validated::failed(io_error_to_status(&e)),
    };

    match fs::metadata(&canonical) {
        Ok(meta) if meta.is_dir() => Validated {
            canonical: Some(canonical),
            status: PathStatus::Active,
            dev: Some(meta.dev()),
        },
        Ok(_) => Validated::failed(PathStatus::NotADirectory),
        Err(e) => Validated::failed(io_error_to_status(&e)),
    }
}

/// Sort entries by their expanded path (stable: entries with the same text keep their
/// file order). Returns, for each position after sorting, the entry's position before.
fn sort_paths(entries: &mut Vec<PathEntry>) -> Vec<usize> {
    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by_cached_key(|&i| expand_tilde(&entries[i].raw));
    let mut unsorted: Vec<Option<PathEntry>> = entries.drain(..).map(Some).collect();
    entries.extend(order.iter().filter_map(|&i| unsorted[i].take()));
    order
}

/// Build processing order: indices sorted by canonical path length (shortest first),
/// then by original index for stable ordering.
fn build_processing_order(entries: &[PathEntry]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..entries.len()).collect();
    let canonical_len = |idx: usize| {
        entries[idx]
            .canonical
            .as_ref()
            .map(|p| p.as_os_str().len())
            .unwrap_or(0)
    };
    order.sort_by(|&a, &b| canonical_len(a).cmp(&canonical_len(b)).then(a.cmp(&b)));
    order
}

/// Find the most specific Active entry that is a strict ancestor of `canonical` and
/// whose rule reaches the entry. A top-level watch entry covers only its direct
/// children's own names, so it counts only for an exclude entry directly inside it
/// (an exclude covers its own name); never for a watch entry, which covers contents.
fn find_fallback_parent(
    entries: &[PathEntry],
    statuses: &[PathStatus],
    idx: usize,
    canonical: &Path,
) -> Option<usize> {
    let action = entries[idx].action;
    let mut best_index: Option<usize> = None;
    let mut best_len: usize = 0;
    for (j, entry_j) in entries.iter().enumerate() {
        if j == idx || !matches!(statuses[j], PathStatus::Active) {
            continue;
        }
        if let Some(ref jc) = entry_j.canonical {
            if entry_j.action == PathAction::WatchTopLevel
                && !(action == PathAction::Exclude && canonical.parent() == Some(jc.as_path()))
            {
                continue;
            }
            let jlen = jc.as_os_str().len();
            if *jc != *canonical && canonical.starts_with(jc) && jlen > best_len {
                best_index = Some(j);
                best_len = jlen;
            }
        }
    }
    best_index
}

/// Compute redundancy statuses for all entries.
///
/// Phase 1 — Same canonical path: the first entry stays Active, the rest are Duplicate.
///
/// Phase 2 — Parent-child relationships (shortest path first). For each Active entry E,
/// find F, the most specific Active ancestor whose rule reaches E (a top-level watch
/// only for an exclude directly inside it):
///   - F watch, E watch or top-level watch on another volume → E stays Active as its
///     own root (`other_volume_in`): a watch does not reach into other volumes.
///   - F watch, E watch or top-level watch → Redundant(F), unless a protect pattern
///     blocks E under F. In that case E stays Active, because it re-includes a protected
///     location and must act as its own root.
///   - F exclude, E exclude → Redundant(F)
///   - otherwise E stays Active and overrides F.
pub(crate) fn compute_statuses(entries: &mut [PathEntry], rules: &ProtectRules) {
    let mut statuses: Vec<PathStatus> = entries
        .iter()
        .map(|e| {
            if e.canonical.is_some() {
                PathStatus::Active // tentative
            } else {
                e.status
            }
        })
        .collect();
    let mut overrides: Vec<Option<usize>> = vec![None; entries.len()];
    let mut other_volume: Vec<Option<usize>> = vec![None; entries.len()];

    // Phase 1: exact-path duplicates
    for i in 0..entries.len() {
        if !matches!(statuses[i], PathStatus::Active) {
            continue;
        }
        let Some(ref canonical_i) = entries[i].canonical else {
            continue;
        };
        for j in (i + 1)..entries.len() {
            if matches!(statuses[j], PathStatus::Active)
                && entries[j].canonical.as_ref() == Some(canonical_i)
            {
                statuses[j] = PathStatus::Duplicate(i);
            }
        }
    }

    // Phase 2: parent-child relationships
    let order = build_processing_order(entries);
    for &idx in &order {
        if !matches!(statuses[idx], PathStatus::Active) {
            continue;
        }
        let Some(canonical) = entries[idx].canonical.as_ref() else {
            continue;
        };

        if let Some(f_idx) = find_fallback_parent(entries, &statuses, idx, canonical) {
            let parent = &entries[f_idx];
            let watch_in_watch =
                parent.action == PathAction::Watch && entries[idx].action.is_watch();
            if watch_in_watch && parent.dev != entries[idx].dev {
                other_volume[idx] = Some(f_idx);
                continue;
            }
            let redundant = if watch_in_watch {
                parent
                    .canonical
                    .as_ref()
                    .is_some_and(|pc| rules.check(pc, canonical).is_none())
            } else {
                parent.action == PathAction::Exclude && entries[idx].action == PathAction::Exclude
            };
            if redundant {
                statuses[idx] = PathStatus::Redundant(f_idx);
            } else {
                overrides[idx] = Some(f_idx);
            }
        }
    }

    for (i, entry) in entries.iter_mut().enumerate() {
        entry.status = statuses[i];
        entry.overrides = overrides[i];
        entry.other_volume_in = other_volume[i];
    }
}

// === Event filtering ===

/// Whether the entry's rule applies to `path`.
fn covers(entry: &ActiveEntry, path: &Path) -> bool {
    match entry.action {
        // Contents only: the watched directory's own name belongs to its parent's rule.
        PathAction::Watch => path != entry.canonical && path.starts_with(&entry.canonical),
        PathAction::WatchTopLevel => path.parent() == Some(entry.canonical.as_path()),
        // The excluded directory's own name is excluded too.
        PathAction::Exclude => path.starts_with(&entry.canonical),
    }
}

/// The most specific active entry whose rule applies to `path`.
pub fn effective_entry<'a>(path: &Path, entries: &'a [ActiveEntry]) -> Option<&'a ActiveEntry> {
    effective_index(path, entries).map(|i| &entries[i])
}

/// Position in `entries` of [`effective_entry`].
fn effective_index(path: &Path, entries: &[ActiveEntry]) -> Option<usize> {
    entries
        .iter()
        .enumerate()
        .filter(|(_, e)| covers(e, path))
        .max_by_key(|(_, e)| e.canonical.as_os_str().len())
        .map(|(i, _)| i)
}

/// The most specific active entry whose rule applies to the items directly inside `dir`.
pub fn entry_for_children<'a>(dir: &Path, entries: &'a [ActiveEntry]) -> Option<&'a ActiveEntry> {
    entries
        .iter()
        .filter(|e| match e.action {
            PathAction::Watch | PathAction::Exclude => dir.starts_with(&e.canonical),
            PathAction::WatchTopLevel => dir == e.canonical,
        })
        .max_by_key(|e| e.canonical.as_os_str().len())
}

/// Whether `path` is an entry's directory or contains one.
///
/// Such folders are never renamed: entries hold their paths as stored on disk, and
/// renaming a folder on the way would make those paths stale, so an exclude inside
/// it would stop matching.
pub fn contains_entry(path: &Path, entries: &[ActiveEntry]) -> bool {
    entries.iter().any(|e| e.canonical.starts_with(path))
}

/// Whether `path` would be converted if it did not contain an entry's folder.
/// Used to tell the user why such a folder keeps its NFD name.
pub fn kept_for_entry(path: &Path, entries: &[ActiveEntry], rules: &ProtectRules) -> bool {
    match effective_entry(path, entries) {
        Some(e) if e.action.is_watch() => {
            rules.check(&e.canonical, path).is_none() && contains_entry(path, entries)
        }
        _ => false,
    }
}

/// Folders already reported by [`note_kept_folder`].
static KEPT_REPORTED: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

/// Log once per folder that an NFD name is kept because the folder holds a
/// configured path.
pub fn note_kept_folder(path: &Path) {
    let mut reported = KEPT_REPORTED.lock().unwrap_or_else(|e| e.into_inner());
    if reported.len() < 10_000 && reported.insert(path.to_path_buf()) {
        log::info!(
            "Kept the name of {}: it contains a watch or exclude path. Rename it yourself and update the path if you want it converted.",
            crate::utils::abbreviate_home_path(path)
        );
    }
}

/// Whether the watcher should convert `path`: it must be covered by a watch rule,
/// not protected below that rule's directory, and not contain any entry's directory.
pub fn should_convert(path: &Path, entries: &[ActiveEntry], rules: &ProtectRules) -> bool {
    converting_entry(path, entries, rules).is_some()
}

/// The watch entry that decides to convert `path`, if [`should_convert`] holds.
fn converting_entry<'a>(
    path: &Path,
    entries: &'a [ActiveEntry],
    rules: &ProtectRules,
) -> Option<&'a ActiveEntry> {
    effective_entry(path, entries).filter(|e| {
        e.action.is_watch()
            && rules.check(&e.canonical, path).is_none()
            && !contains_entry(path, entries)
    })
}

/// Whether `path` is on the volume of `entry`'s folder: a watch path does not reach
/// into another volume mounted inside it. The item's own device decides (a mount
/// point and everything inside carry the inner volume's device; a symlink carries
/// the device of the folder holding it). `true` if it cannot be read: a rename then
/// finds it gone.
pub fn on_entry_volume(path: &Path, entry: &ActiveEntry) -> bool {
    use std::os::unix::fs::MetadataExt;
    fs::symlink_metadata(path).map_or(true, |m| m.dev() == entry.dev)
}

/// [`should_convert`], and the item is on the volume of the entry that decides it.
/// Reads the item's metadata, so it is meant right before a rename.
pub fn should_convert_on_disk(path: &Path, entries: &[ActiveEntry], rules: &ProtectRules) -> bool {
    converting_entry(path, entries, rules).is_some_and(|e| on_entry_volume(path, e))
}

/// The device of `path`, or of its nearest existing ancestor; `None` if none can be
/// read.
pub fn nearest_device(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    path.ancestors()
        .find_map(|p| fs::symlink_metadata(p).ok())
        .map(|m| m.dev())
}

/// What the watcher does with one path, and which rule decides it.
/// Entry indexes refer to `Config::paths`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Converted when its name is NFD.
    Convert { entry: usize },
    /// Never renamed because of a protect pattern.
    Protected { entry: usize, pattern: String },
    /// Not watched because of an exclude entry.
    Excluded { entry: usize },
    /// Kept because it is the folder of an entry (watch or exclude) or contains one;
    /// `entry` is the nearest such entry. Also the answer for a path no entry covers
    /// that holds an entry's folder (an entry's own folder, or `/`): that reason stays
    /// true if a watch covering it is added.
    ContainsEntryPath { entry: usize },
    /// Not converted: on a different volume from the entry's folder (add a folder on
    /// that volume as its own entry to convert it).
    OtherVolume { entry: usize },
    /// Not covered by any entry, and holds no entry's folder.
    NotWatched,
}

/// Explain the watcher's decision for `path` (absolute, as returned by
/// [`resolve_check_path`]). Uses the same rules as [`should_convert_on_disk`]. `dev`
/// is the device of the item, or of its nearest existing folder ([`nearest_device`]);
/// `None` skips the volume check. An exclude without a usable folder is judged before
/// the protect patterns, as an exclude entry with its folder overrides them.
pub fn explain(path: &Path, config: &Config, dev: Option<u64>) -> Decision {
    // `index[i]` is the position in `config.paths` of `entries[i]`.
    let (index, entries): (Vec<usize>, Vec<ActiveEntry>) =
        config.active_entries_indexed().into_iter().unzip();
    // The nearest entry folder at or below `path`, if any.
    let contained = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e.canonical.starts_with(path))
        .min_by_key(|(_, e)| e.canonical.as_os_str().len())
        .map(|(i, _)| index[i]);

    let decided = effective_index(path, &entries).map(|i| (index[i], &entries[i]));
    let decision = match decided {
        Some((entry, e)) if e.action == PathAction::Exclude => Decision::Excluded { entry },
        Some((entry, e)) => {
            // Excludes without a usable folder first, as one with its folder would
            // decide; together, so the shallowest of them decides.
            let missing = ProtectRules::empty().with_excluded_paths(
                config
                    .missing_excludes()
                    .map(|(_, x, p)| (x.raw.clone(), p)),
            );
            let excluded = missing.check(&e.canonical, path).and_then(|raw| {
                config
                    .missing_excludes()
                    .find(|(_, x, _)| x.raw == raw)
                    .map(|(i, _, _)| i)
            });
            if let Some(i) = excluded {
                Decision::Excluded { entry: i }
            } else if let Some(pattern) = config.protect_rules().check(&e.canonical, path) {
                Decision::Protected {
                    entry,
                    pattern: pattern.to_string(),
                }
            } else if let Some(c) = contained {
                Decision::ContainsEntryPath { entry: c }
            } else {
                Decision::Convert { entry }
            }
        }
        None => match contained {
            Some(c) => Decision::ContainsEntryPath { entry: c },
            None => Decision::NotWatched,
        },
    };
    match (decision, decided) {
        (Decision::Convert { entry } | Decision::Protected { entry, .. }, Some((_, e)))
            if dev.is_some_and(|d| d != e.dev) =>
        {
            Decision::OtherVolume { entry }
        }
        (decision, _) => decision,
    }
}

/// Turn user input into the absolute path the watcher would see: `~` expanded,
/// relative paths taken from the current directory, and the existing part of the
/// parent folder resolved through symlinks (the last component is kept as typed,
/// so a symlink is judged by its own name). Text that names no item of its own (`/`,
/// or ending in `..`, `/` or `/.`, as in `link/`) is the folder it leads to, through
/// a symlink too, as in a Name mode conversion. Where `link/` or `link/.` leads to no
/// folder (a dangling link, a link to a file, a missing folder), the last component
/// is kept as typed.
pub fn resolve_check_path(raw: &str) -> PathBuf {
    let expanded = expand_tilde(raw);
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .map(|d| d.join(&expanded))
            .unwrap_or(expanded)
    };
    match (absolute.parent(), absolute.file_name()) {
        (Some(parent), Some(name)) => {
            // Ends in `/` or `/.`: the folder it leads to, if there is one.
            if crate::normalizer::leads_to_folder(&absolute)
                && let (folder, true) = protect::resolve_path(&absolute)
                && fs::metadata(&folder).is_ok_and(|m| m.is_dir())
            {
                return folder;
            }
            protect::resolve_path(parent).0.join(name)
        }
        // Ends in `..` (or is `/`): the folder it leads to.
        _ => protect::resolve_path(&absolute).0,
    }
}

// === Loading, migration and saving ===

/// Build the model from a current-version file.
fn config_from_file(file: versions::Current) -> Config {
    use versions::v3::Action;
    let paths = file
        .paths
        .into_iter()
        .map(|e| {
            let action = match e.action {
                Action::Watch => PathAction::Watch,
                Action::WatchTopLevel => PathAction::WatchTopLevel,
                Action::Exclude => PathAction::Exclude,
            };
            PathEntry::unvalidated(e.path, action)
        })
        .collect();
    let protect = match file.protect_patterns {
        Some(list) => list.iter().map(|p| ProtectPattern::parse(p)).collect(),
        None => protect::DEFAULT_PROTECT_PATTERNS
            .iter()
            .map(|p| ProtectPattern::parse(p))
            .collect(),
    };
    // Paths and patterns are checked against the file system here, once.
    let mut config = Config { paths, protect };
    config.refresh_statuses();
    config
}

/// Parse config text of any supported version.
/// Returns the config and the version the text was written in.
pub fn parse_config_text(content: &str) -> Result<(Config, u32), ConfigError> {
    let (file, version) = versions::parse(content)?;
    Ok((config_from_file(file), version))
}

/// Load configuration from the default config path.
/// Returns (Config, Option<ConfigError>).
/// File not found → default config (default protect patterns), no error.
/// Parse error → default config with error.
pub fn load_config() -> (Config, Option<ConfigError>) {
    load_config_from(&CONFIG_PATH)
}

pub fn load_config_from(path: &Path) -> (Config, Option<ConfigError>) {
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Config::default(), None),
        Err(e) => return (Config::default(), Some(ConfigError::Io(e))),
    };

    match parse_config_text(&content) {
        Ok((config, _)) => (config, None),
        Err(e) => (Config::default(), Some(e)),
    }
}

/// Protect rules for a manual conversion (Browser, `nfd2nfc convert`): the saved
/// patterns, or the defaults when there is no config file, plus the active watch
/// and `watch_top_level` folders, from which a target the watcher decides by one
/// is judged (`ProtectRules::protecting`). A file that cannot be read (any load error, `TooNew` included) is an error, not the defaults: the
/// user's own patterns would be missing. Callers refuse the conversion with
/// `ConfigError::describe` and a hint (fix the file, or convert without protection).
pub fn load_protect_rules() -> Result<ProtectRules, ConfigError> {
    load_protect_rules_from(&CONFIG_PATH)
}

/// `load_protect_rules` for the config file at `path`.
pub fn load_protect_rules_from(path: &Path) -> Result<ProtectRules, ConfigError> {
    match load_config_from(path) {
        (config, None) => {
            let (top_level, watch): (Vec<_>, Vec<_>) = config
                .active_entries()
                .into_iter()
                .filter(|e| e.action.is_watch())
                .partition(|e| e.action == PathAction::WatchTopLevel);
            Ok(config
                .protect_rules()
                .with_watch_roots(watch.into_iter().map(|e| e.canonical))
                .with_top_level_roots(top_level.into_iter().map(|e| e.canonical)))
        }
        (_, Some(e)) => Err(e),
    }
}

fn sibling_backup(path: &Path, suffix: &str) -> PathBuf {
    let mut s: OsString = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Write `bytes` to a new `<file><suffix>`, or `<file><suffix>.1`, `.2`, … if that
/// name is taken. Names are claimed with `create_new`, so nothing is overwritten.
fn create_backup(
    path: &Path,
    suffix: &str,
    bytes: &[u8],
    permissions: Option<fs::Permissions>,
) -> std::io::Result<PathBuf> {
    for i in 0u32.. {
        let backup = if i == 0 {
            sibling_backup(path, suffix)
        } else {
            sibling_backup(path, &format!("{suffix}.{i}"))
        };
        let mut file = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&backup)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let result = (|| {
            // Permissions first, so the contents are never readable more widely.
            if let Some(p) = &permissions {
                file.set_permissions(p.clone())?;
            }
            file.write_all(bytes)?;
            file.sync_all()
        })();
        return match result {
            Ok(()) => Ok(backup),
            Err(e) => {
                let _ = fs::remove_file(&backup);
                Err(e)
            }
        };
    }
    unreachable!("an unused backup name exists")
}

/// Read the file at `path`, or `None` if there is none.
fn read_existing(path: &Path) -> Result<Option<Vec<u8>>, ConfigError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Create a new, uniquely named temporary file in `dir`.
fn create_temp_file(dir: &Path, name: &str) -> std::io::Result<(PathBuf, fs::File)> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    loop {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".{name}.{}.{n}.tmp", std::process::id()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(f) => return Ok((tmp, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Replace the file at `path` with `text` so that readers never see a partial file.
/// With `backup` (`(suffix, old contents)`), the old contents are saved next to
/// `path` once the new file is ready, right before it replaces the old one; returns
/// the backup's path. Nothing is left behind when it fails.
///
/// A symlink is kept: its target is replaced (or created) instead. The target's
/// permissions are kept. A file this user may not write (not writable by its owner,
/// owned by another user, or refused by `access(W_OK)`) is refused: replacing it
/// through the folder would bypass its permissions and change its owner. Hard links
/// to the file are not kept (the file gets a new inode).
fn write_atomic(
    path: &Path,
    text: &str,
    backup: Option<(&str, &[u8])>,
) -> std::io::Result<Option<PathBuf>> {
    let (target, via_link) = match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => match fs::canonicalize(path) {
            Ok(target) => (target, true),
            // Dangling link: create the file it points to.
            Err(_) => (link_destination(path)?, true),
        },
        _ => (path.to_path_buf(), false),
    };
    let dir = match target.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    // The config folder is created as needed, but not folders a symlink points into
    // (an unmounted volume, say).
    if !via_link {
        fs::create_dir_all(&dir)?;
    }
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config".to_string());
    let meta = fs::metadata(&target).ok();
    if meta.as_ref().is_some_and(|m| !may_replace(&target, m)) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "{} is not writable (no write permission for its owner, owned by another user, or refused by an ACL, a file flag or a read-only volume); fix its owner or permissions",
                target.display()
            ),
        ));
    }
    let permissions = meta.map(|m| m.permissions());

    let (tmp, mut file) = create_temp_file(&dir, &name)?;
    let mut saved = None;
    let result = (|| {
        // Permissions first, so the contents are never readable more widely.
        if let Some(p) = &permissions {
            file.set_permissions(p.clone())?;
        }
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        if let Some((suffix, bytes)) = backup {
            saved = Some(create_backup(path, suffix, bytes, permissions.clone())?);
        }
        fs::rename(&tmp, &target)?;
        // Make the rename itself durable (best effort).
        if let Ok(d) = fs::File::open(&dir) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        if let Some(b) = &saved {
            let _ = fs::remove_file(b);
        }
        return Err(e);
    }
    Ok(saved)
}

/// Replace (or create) the file at `path` with `text` atomically: readers see the old
/// or the new contents, never a part. Same rules as config saves (`write_atomic`): a
/// symlink is kept (its target is replaced), permissions are kept, and a file this
/// user may not replace is refused. Used for the launchd plist.
pub fn write_file_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    write_atomic(path, text, None).map(|_| ())
}

/// Whether this user may replace the existing file at `path`: its owner may write it
/// (mode bit `0o200`), it is owned by this user, and `access(W_OK)` allows writing
/// it. The mode bit is checked because `access` lets root write any file.
fn may_replace(path: &Path, meta: &fs::Metadata) -> bool {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    // SAFETY: `getuid` has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    if !owner_may_write(meta.mode()) || meta.uid() != uid {
        return false;
    }
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c_path` is a valid NUL-terminated string that outlives the call.
    unsafe { libc::access(c_path.as_ptr(), libc::W_OK) == 0 }
}

/// Whether file mode `mode` lets the owner write (bit `0o200`).
fn owner_may_write(mode: u32) -> bool {
    mode & 0o200 != 0
}

/// Where the symlink chain starting at `path` ends (an item that is not a symlink,
/// or a name that does not exist). Relative links are taken from their own folder.
fn link_destination(path: &Path) -> std::io::Result<PathBuf> {
    let mut cur = path.to_path_buf();
    for _ in 0..40 {
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let next = fs::read_link(&cur)?;
                cur = if next.is_absolute() {
                    next
                } else {
                    cur.parent().unwrap_or(Path::new(".")).join(next)
                };
            }
            _ => return Ok(cur),
        }
    }
    Err(std::io::Error::from_raw_os_error(libc::ELOOP))
}

/// A config file rewritten from an older version.
#[derive(Debug)]
pub struct Migration {
    pub from: u32,
    pub backup: PathBuf,
}

/// Rewrite a config file from an older version in the current format.
/// Returns the migration if one happened. On error the original file is untouched.
/// Files that do not parse are left alone; loading reports their error.
pub fn migrate_config() -> Result<Option<Migration>, ConfigError> {
    migrate_config_at(&CONFIG_PATH)
}

pub fn migrate_config_at(path: &Path) -> Result<Option<Migration>, ConfigError> {
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        // Not text: it does not parse either (see below).
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidData
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e.into()),
    };
    let Ok((file, from)) = versions::parse(&content) else {
        return Ok(None);
    };
    if from >= CURRENT_VERSION {
        return Ok(None);
    }
    let config = config_from_file(file);
    let suffix = format!(".v{from}.bak");
    let backup = write_atomic(
        path,
        &config.to_toml_string(),
        Some((&suffix, content.as_bytes())),
    )?;
    Ok(backup.map(|backup| Migration { from, backup }))
}

/// Quote a string as a TOML basic string.
fn toml_basic_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

impl Config {
    /// Re-validate all paths and patterns, sort both lists, and recompute statuses.
    pub fn refresh_statuses(&mut self) {
        self.refresh_statuses_tracked();
    }

    /// [`Config::refresh_statuses`], returning for each path entry's new position its
    /// position before, so a caller can follow entries through the sort (entries with
    /// the same text cannot be told apart otherwise).
    pub fn refresh_statuses_tracked(&mut self) -> Vec<usize> {
        protect::sort_patterns(&mut self.protect);
        protect::refresh_pattern_statuses(&mut self.protect);
        let rules = ProtectRules::new(&self.protect);

        for entry in &mut self.paths {
            entry.revalidate();
        }
        let order = sort_paths(&mut self.paths);
        compute_statuses(&mut self.paths, &rules);
        order
    }

    /// Extract active entries for watcher event filtering.
    pub fn active_entries(&self) -> Vec<ActiveEntry> {
        self.active_entries_indexed()
            .into_iter()
            .map(|(_, e)| e)
            .collect()
    }

    /// Active entries with their index in `paths` (as numbered by `config list`).
    pub fn active_entries_indexed(&self) -> Vec<(usize, ActiveEntry)> {
        self.paths
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e.status, PathStatus::Active))
            .filter_map(|(i, e)| {
                let entry = ActiveEntry {
                    canonical: e.canonical.clone()?,
                    action: e.action,
                    dev: e.dev?,
                };
                Some((i, entry))
            })
            .collect()
    }

    /// Compiled protect rules for this config.
    pub fn protect_rules(&self) -> ProtectRules {
        ProtectRules::new(&self.protect)
    }

    /// Protect rules the watcher works with: the patterns, plus exclude entries
    /// without a usable folder (missing, not a directory, or not accessible), so that
    /// they still apply when it appears (until the
    /// entries are checked again). Uses paths resolved earlier; no file system access.
    pub fn watch_protect_rules(&self) -> ProtectRules {
        self.protect_rules()
            .with_excluded_paths(self.missing_excludes().map(|(_, e, p)| (e.raw.clone(), p)))
    }

    /// Exclude entries without a usable folder, with their index and the path they
    /// stand for.
    fn missing_excludes(&self) -> impl Iterator<Item = (usize, &PathEntry, PathBuf)> {
        self.paths.iter().enumerate().filter_map(|(i, e)| {
            if e.action != PathAction::Exclude || e.canonical.is_some() {
                return None;
            }
            e.missing_path.clone().map(|p| (i, e, p))
        })
    }

    /// Index of an existing entry for the same directory as `raw`, if any.
    /// Compares canonical paths, or expanded paths when either does not exist.
    pub fn find_path(&self, raw: &str) -> Option<usize> {
        let canonical = validate_path(raw).canonical;
        let expanded = expand_tilde(raw);
        self.paths
            .iter()
            .position(|e| match (&canonical, &e.canonical) {
                (Some(a), Some(b)) => a == b,
                _ => expand_tilde(&e.raw) == expanded,
            })
    }

    /// Index of an existing pattern equivalent to `raw`, ignoring the index `skip`.
    pub fn find_pattern(&self, raw: &str, skip: Option<usize>) -> Option<usize> {
        let candidate = ProtectPattern::new(raw);
        self.protect
            .iter()
            .enumerate()
            .find(|(i, p)| Some(*i) != skip && p.same_as(&candidate))
            .map(|(i, _)| i)
    }

    /// Replace the protect patterns with the defaults.
    pub fn reset_protect_patterns(&mut self) {
        self.protect = protect::default_patterns();
    }

    /// Render the config file text.
    fn to_toml_string(&self) -> String {
        let mut sorted = self.clone();
        protect::sort_patterns(&mut sorted.protect);
        sort_paths(&mut sorted.paths);

        let mut out = format!("{} = {CURRENT_VERSION}\n\n", versions::VERSION_KEY);
        if sorted.protect.is_empty() {
            out.push_str("protect_patterns = []\n");
        } else {
            out.push_str("protect_patterns = [\n");
            for p in &sorted.protect {
                out.push_str("    ");
                out.push_str(&toml_basic_string(&p.raw));
                out.push_str(",\n");
            }
            out.push_str("]\n");
        }
        for e in &sorted.paths {
            out.push_str("\n[[paths]]\n");
            out.push_str(&format!("path = {}\n", toml_basic_string(&e.raw)));
            out.push_str(&format!("action = \"{}\"\n", e.action.config_str()));
        }
        out
    }

    /// Save config to file.
    ///
    /// The existing file is checked first: one written by a newer version is never
    /// overwritten, one from an older version is backed up as `<file>.v<N>.bak`, and
    /// one that cannot be parsed is backed up as `<file>.invalid.bak`.
    pub fn save_to_file(&self, path: &Path) -> Result<(), ConfigError> {
        const INVALID: &str = ".invalid.bak";
        // A file that cannot be read is never replaced: its contents are unknown.
        let existing = read_existing(path)?;
        let suffix = match existing.as_deref().map(std::str::from_utf8) {
            None => None,
            // Checked without upgrading it: only its version is needed.
            Some(Ok(text)) => match versions::version(text) {
                Err(ConfigError::TooNew(v)) => return Err(ConfigError::TooNew(v)),
                Ok(from) if from < CURRENT_VERSION => Some(format!(".v{from}.bak")),
                Ok(_) => None,
                Err(_) => Some(INVALID.to_string()),
            },
            Some(Err(_)) => Some(INVALID.to_string()),
        };
        let backup = suffix.as_deref().zip(existing.as_deref());
        write_atomic(path, &self.to_toml_string(), backup)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_tracks_entries_through_the_sort() {
        let mut config = Config::default();
        for raw in [
            "/nonexistent-nfd2nfc/b",
            "/nonexistent-nfd2nfc/a",
            "/nonexistent-nfd2nfc/b",
        ] {
            config
                .paths
                .push(PathEntry::new(PathBuf::from(raw), PathAction::Watch));
        }
        config.paths[2].action = PathAction::Exclude;
        let order = config.refresh_statuses_tracked();
        assert_eq!(order, [1, 0, 2]);
        let actions: Vec<PathAction> = config.paths.iter().map(|e| e.action).collect();
        assert_eq!(
            actions,
            [PathAction::Watch, PathAction::Watch, PathAction::Exclude]
        );
        assert_eq!(config.paths[0].raw, "/nonexistent-nfd2nfc/a");
    }
    use crate::protect::{DEFAULT_PROTECT_PATTERNS, PatternStatus, TargetScope};
    use tempfile::TempDir;

    /// Build a PathEntry with a synthetic canonical path (no filesystem access needed).
    fn make_entry(canonical: &str, action: PathAction) -> PathEntry {
        PathEntry {
            raw: canonical.to_string(),
            action,
            canonical: Some(PathBuf::from(canonical)),
            dev: Some(1),
            status: PathStatus::Active,
            overrides: None,
            other_volume_in: None,
            missing_path: None,
        }
    }

    fn make_not_found(raw: &str) -> PathEntry {
        PathEntry {
            raw: raw.to_string(),
            action: PathAction::Watch,
            canonical: None,
            dev: None,
            status: PathStatus::NotFound,
            overrides: None,
            other_volume_in: None,
            missing_path: None,
        }
    }

    fn rules(patterns: &[&str]) -> ProtectRules {
        let ps: Vec<ProtectPattern> = patterns.iter().map(|p| ProtectPattern::new(p)).collect();
        ProtectRules::new(&ps)
    }

    fn statuses(entries: &mut [PathEntry]) {
        compute_statuses(entries, &ProtectRules::empty());
    }

    fn active(path: &str, action: PathAction) -> ActiveEntry {
        ActiveEntry {
            canonical: PathBuf::from(path),
            action,
            dev: 0,
        }
    }

    use PathAction::{Exclude, Watch, WatchTopLevel};

    // --- compute_statuses ---

    #[test]
    fn duplicate_paths() {
        let mut entries = vec![
            make_entry("/a", Watch),
            make_entry("/a", Exclude),
            make_entry("/a", WatchTopLevel),
        ];
        statuses(&mut entries);
        assert_eq!(entries[0].status, PathStatus::Active);
        assert_eq!(entries[1].status, PathStatus::Duplicate(0));
        assert_eq!(entries[2].status, PathStatus::Duplicate(0));
    }

    #[test]
    fn watch_under_watch_is_redundant() {
        let mut entries = vec![make_entry("/a", Watch), make_entry("/a/b", Watch)];
        statuses(&mut entries);
        assert_eq!(entries[0].status, PathStatus::Active);
        assert_eq!(entries[1].status, PathStatus::Redundant(0));
    }

    #[test]
    fn top_level_under_watch_is_redundant() {
        let mut entries = vec![make_entry("/a", Watch), make_entry("/a/b", WatchTopLevel)];
        statuses(&mut entries);
        assert_eq!(entries[1].status, PathStatus::Redundant(0));
    }

    #[test]
    fn exclude_under_watch_overrides() {
        let mut entries = vec![make_entry("/a", Watch), make_entry("/a/b", Exclude)];
        statuses(&mut entries);
        assert_eq!(entries[1].status, PathStatus::Active);
        assert_eq!(entries[1].overrides, Some(0));
    }

    #[test]
    fn watch_under_exclude_overrides() {
        let mut entries = vec![make_entry("/a", Exclude), make_entry("/a/b", Watch)];
        statuses(&mut entries);
        assert_eq!(entries[1].status, PathStatus::Active);
        assert_eq!(entries[1].overrides, Some(0));
    }

    #[test]
    fn exclude_under_exclude_is_redundant() {
        let mut entries = vec![make_entry("/a", Exclude), make_entry("/a/b", Exclude)];
        statuses(&mut entries);
        assert_eq!(entries[1].status, PathStatus::Redundant(0));
    }

    #[test]
    fn top_level_parent_does_not_cover_children() {
        let mut entries = vec![make_entry("/a", WatchTopLevel), make_entry("/a/b", Watch)];
        statuses(&mut entries);
        assert_eq!(entries[1].status, PathStatus::Active);
        assert!(entries[1].overrides.is_none());
    }

    #[test]
    fn exclude_directly_inside_top_level_overrides_it() {
        let mut entries = vec![make_entry("/a", WatchTopLevel), make_entry("/a/b", Exclude)];
        statuses(&mut entries);
        assert_eq!(entries[1].status, PathStatus::Active);
        assert_eq!(entries[1].overrides, Some(0));

        // Not redundant to an outer exclude: the top-level watch would convert its name.
        let mut entries = vec![
            make_entry("/a", Exclude),
            make_entry("/a/b", WatchTopLevel),
            make_entry("/a/b/c", Exclude),
            make_entry("/a/b/c/d", Exclude),
        ];
        statuses(&mut entries);
        assert_eq!(entries[1].overrides, Some(0));
        assert_eq!(entries[2].status, PathStatus::Active);
        assert_eq!(entries[2].overrides, Some(1));
        // Deeper down the top-level watch does not reach.
        assert_eq!(entries[3].status, PathStatus::Redundant(2));
        let config = Config {
            paths: entries,
            protect: Vec::new(),
        };
        let active = config.active_entries();
        let none = ProtectRules::empty();
        assert!(!should_convert(Path::new("/a/b/c"), &active, &none));
        assert!(should_convert(Path::new("/a/b/x"), &active, &none));
    }

    #[test]
    fn nearest_parent_is_used() {
        let mut entries = vec![
            make_entry("/a", Watch),
            make_entry("/a/b", Exclude),
            make_entry("/a/b/c", Watch),
        ];
        statuses(&mut entries);
        assert_eq!(entries[1].overrides, Some(0));
        assert_eq!(entries[2].status, PathStatus::Active);
        assert_eq!(entries[2].overrides, Some(1));
    }

    #[test]
    fn not_found_entry_keeps_status() {
        let mut entries = vec![make_entry("/a", Watch), make_not_found("/nonexistent")];
        statuses(&mut entries);
        assert_eq!(entries[0].status, PathStatus::Active);
        assert_eq!(entries[1].status, PathStatus::NotFound);
    }

    #[test]
    fn empty_entries() {
        let mut entries: Vec<PathEntry> = vec![];
        statuses(&mut entries);
    }

    #[test]
    fn protected_nested_watch_stays_active_and_converts() {
        let r = rules(&["/h/Library"]);
        let mut entries = vec![make_entry("/h", Watch), make_entry("/h/Library/X", Watch)];
        compute_statuses(&mut entries, &r);
        assert_eq!(entries[1].status, PathStatus::Active);
        assert_eq!(entries[1].overrides, Some(0));

        let active: Vec<ActiveEntry> = entries
            .iter()
            .map(|e| active(e.canonical.as_ref().unwrap().to_str().unwrap(), e.action))
            .collect();
        assert!(should_convert(Path::new("/h/Library/X/f"), &active, &r));
        assert!(!should_convert(Path::new("/h/Library/Y/f"), &active, &r));
        assert!(should_convert(Path::new("/h/Docs/f"), &active, &r));
    }

    #[test]
    fn nested_watch_on_other_volume_is_its_own_entry() {
        let on = |path, action, dev| PathEntry {
            dev: Some(dev),
            ..make_entry(path, action)
        };
        let mut entries = vec![
            on("/a", Watch, 1),
            on("/a/m", Watch, 2),
            on("/a/m/x", Exclude, 2),
            on("/a/m/y", Watch, 2),
            on("/a/n", WatchTopLevel, 2),
            on("/a/e", Exclude, 2),
            on("/b", Exclude, 1),
            on("/b/c", Exclude, 2),
        ];
        statuses(&mut entries);
        assert_eq!(entries[1].status, PathStatus::Active);
        assert_eq!(entries[1].other_volume_in, Some(0));
        assert_eq!(entries[1].overrides, None);
        assert_eq!(entries[2].overrides, Some(1));
        assert_eq!(entries[3].status, PathStatus::Redundant(1));
        assert_eq!(entries[4].status, PathStatus::Active);
        assert_eq!(entries[4].other_volume_in, Some(0));
        // Exclusion is by path: other volumes do not matter.
        assert_eq!(entries[5].overrides, Some(0));
        assert_eq!(entries[5].other_volume_in, None);
        assert_eq!(entries[7].status, PathStatus::Redundant(6));
    }

    #[test]
    fn mounted_volume_inside_watch_is_active() {
        // `/dev` is a separate file system on macOS.
        let mut config = Config {
            paths: vec![
                PathEntry::from_raw("/".into(), Watch),
                PathEntry::from_raw("/dev".into(), Watch),
            ],
            protect: Vec::new(),
        };
        config.refresh_statuses();
        assert_ne!(config.paths[0].dev, config.paths[1].dev);
        assert_eq!(config.paths[1].status, PathStatus::Active);
        assert_eq!(config.paths[1].other_volume_in, Some(0));
    }

    // --- effective_entry / should_convert ---

    #[test]
    fn watch_root_itself_is_not_covered() {
        let entries = vec![active("/a", Watch)];
        assert!(effective_entry(Path::new("/a"), &entries).is_none());
        assert!(effective_entry(Path::new("/a/x"), &entries).is_some());
    }

    #[test]
    fn exclude_covers_itself() {
        let entries = vec![active("/a", Watch), active("/a/b", Exclude)];
        let e = effective_entry(Path::new("/a/b"), &entries).unwrap();
        assert_eq!(e.action, Exclude);
        let r = ProtectRules::empty();
        assert!(!should_convert(Path::new("/a/b"), &entries, &r));
        assert!(!should_convert(Path::new("/a/b/c"), &entries, &r));
        assert!(should_convert(Path::new("/a/c"), &entries, &r));
    }

    #[test]
    fn top_level_covers_direct_children_only() {
        let entries = vec![active("/a", WatchTopLevel)];
        let r = ProtectRules::empty();
        assert!(should_convert(Path::new("/a/x"), &entries, &r));
        assert!(!should_convert(Path::new("/a/x/y"), &entries, &r));
        assert!(!should_convert(Path::new("/a"), &entries, &r));
    }

    #[test]
    fn nearest_entry_wins() {
        let entries = vec![
            active("/a", Watch),
            active("/a/b", Exclude),
            active("/a/b/c", Watch),
        ];
        let r = ProtectRules::empty();
        assert!(!should_convert(Path::new("/a/b/x"), &entries, &r));
        assert!(should_convert(Path::new("/a/b/c/x"), &entries, &r));
        // The re-included directory's own name follows the exclude rule.
        assert!(!should_convert(Path::new("/a/b/c"), &entries, &r));
    }

    #[test]
    fn entry_dirs_and_their_ancestors_are_not_renamed() {
        let entries = vec![
            active("/w", Watch),
            active("/w/프로젝트/archive", Exclude),
            active("/w/a/b", WatchTopLevel),
        ];
        let r = ProtectRules::empty();
        // Ancestors of entries and the entries' own folders stay.
        assert!(!should_convert(Path::new("/w/프로젝트"), &entries, &r));
        assert!(!should_convert(Path::new("/w/a"), &entries, &r));
        assert!(!should_convert(Path::new("/w/a/b"), &entries, &r));
        // Siblings and contents are converted as before.
        assert!(should_convert(Path::new("/w/프로젝트/doc"), &entries, &r));
        assert!(should_convert(Path::new("/w/a/b/x"), &entries, &r));
    }

    #[test]
    fn rule_for_children() {
        let entries = vec![
            active("/w", Watch),
            active("/w/x", Exclude),
            active("/w/t", WatchTopLevel),
        ];
        let rule = |p: &str| entry_for_children(Path::new(p), &entries).map(|e| e.action);
        assert_eq!(rule("/w"), Some(Watch));
        assert_eq!(rule("/w/a/b"), Some(Watch));
        assert_eq!(rule("/w/x/y"), Some(Exclude));
        assert_eq!(rule("/w/t"), Some(WatchTopLevel));
        // Below a top-level entry the outer watch applies again.
        assert_eq!(rule("/w/t/deep"), Some(Watch));
        assert_eq!(rule("/elsewhere"), None);
        // Same answer as effective_entry for an item inside the folder.
        for dir in ["/w", "/w/a", "/w/x", "/w/t", "/w/t/deep", "/elsewhere"] {
            let child = Path::new(dir).join("item");
            assert_eq!(
                entry_for_children(Path::new(dir), &entries),
                effective_entry(&child, &entries),
                "{dir}"
            );
        }
    }

    #[test]
    fn watch_protect_rules_cover_missing_excludes() {
        let temp = TempDir::new().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let gone = root.join("gone");
        let odd = root.join("a?b");
        let mut config = Config {
            paths: vec![
                PathEntry::new(root.clone(), Watch),
                PathEntry::new(gone.clone(), Exclude),
                PathEntry::new(odd.clone(), Exclude),
            ],
            protect: Vec::new(),
        };
        config.refresh_statuses();
        let entries = config.active_entries();
        assert_eq!(entries.len(), 1);
        let watch = config.watch_protect_rules();
        // Created after the last check: still excluded, its own name included.
        for p in [gone.clone(), gone.join("x"), odd.join("y")] {
            assert!(!should_convert(&p, &entries, &watch), "{}", p.display());
        }
        assert!(should_convert(&root.join("axb"), &entries, &watch));
        // Manual conversion does not use exclude entries.
        assert!(should_convert(
            &gone.join("x"),
            &entries,
            &config.protect_rules()
        ));
        let gone_idx = config
            .paths
            .iter()
            .position(|e| e.raw == gone.to_string_lossy())
            .unwrap();
        assert_eq!(
            explain(&gone.join("x"), &config, None),
            Decision::Excluded { entry: gone_idx }
        );
        // The fingerprint does not depend on anything but the config.
        let fp = || {
            crate::scan::rules_fingerprint(
                &crate::scan::with_inodes(&config.active_entries()),
                &config.watch_protect_rules(),
            )
        };
        assert_eq!(fp(), fp());
    }

    #[test]
    fn relative_missing_exclude_protects_nothing() {
        let temp = TempDir::new().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let mut config = Config {
            paths: vec![
                PathEntry::new(root.clone(), Watch),
                PathEntry::new(PathBuf::from("Downloads"), Exclude),
            ],
            protect: Vec::new(),
        };
        config.refresh_statuses();
        let entries = config.active_entries();
        let watch = config.watch_protect_rules();
        assert!(should_convert(
            &root.join("Downloads").join("x"),
            &entries,
            &watch
        ));
    }

    #[test]
    fn relative_path_is_not_found() {
        // Even when it names an existing folder in the current directory.
        let cwd = std::env::current_dir().unwrap();
        let name = cwd
            .read_dir()
            .unwrap()
            .flatten()
            .find(|e| e.path().is_dir());
        let name = name.unwrap().file_name().into_string().unwrap();
        for raw in [name.as_str(), ".", "./", ""] {
            let entry = PathEntry::from_raw(raw.into(), Watch);
            assert_eq!(entry.status, PathStatus::NotFound, "{raw:?}");
            assert_eq!(entry.canonical, None, "{raw:?}");
        }
    }

    #[test]
    fn path_text_is_taken_as_written() {
        let temp = TempDir::new().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        fs::create_dir(root.join("proj")).unwrap();
        fs::create_dir(root.join("proj ")).unwrap();
        let spaced = format!("{}/proj ", root.display());
        let entry = PathEntry::from_raw(spaced.clone(), Watch);
        assert_eq!(entry.canonical, Some(root.join("proj ")));

        let config = Config {
            paths: vec![PathEntry::new(root.join("proj"), Watch)],
            protect: Vec::new(),
        };
        assert_eq!(
            config.find_path(&format!("{}/proj", root.display())),
            Some(0)
        );
        assert_eq!(config.find_path(&spaced), None);
        // Leading space: relative text, not the folder.
        let leading = PathEntry::from_raw(format!(" {}", root.join("proj").display()), Watch);
        assert_eq!(leading.status, PathStatus::NotFound);
    }

    #[test]
    fn explains_decisions() {
        let temp = TempDir::new().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let ex = root.join("ex");
        let nested = root.join("a").join("inner");
        fs::create_dir_all(&ex).unwrap();
        fs::create_dir_all(&nested).unwrap();
        let mut config = Config {
            paths: vec![
                PathEntry::new(root.clone(), Watch),
                PathEntry::new(ex.clone(), Exclude),
                // An exclude inside a watch stays active (it overrides the watch).
                PathEntry::new(nested.clone(), Exclude),
            ],
            protect: vec![ProtectPattern::new(".*")],
        };
        config.refresh_statuses();
        let idx = |p: &Path| {
            config
                .paths
                .iter()
                .position(|e| e.canonical.as_deref() == Some(p))
                .unwrap()
        };

        assert_eq!(
            explain(&root.join("doc.txt"), &config, nearest_device(&root)),
            Decision::Convert { entry: idx(&root) }
        );
        assert_eq!(
            explain(&root.join(".git"), &config, None),
            Decision::Protected {
                entry: idx(&root),
                pattern: ".*".into()
            }
        );
        assert_eq!(
            explain(&ex.join("x"), &config, None),
            Decision::Excluded { entry: idx(&ex) }
        );
        assert_eq!(
            explain(&root.join("a"), &config, None),
            Decision::ContainsEntryPath {
                entry: idx(&nested)
            }
        );
        assert_eq!(
            explain(Path::new("/nonexistent/x"), &config, None),
            Decision::NotWatched
        );
        // On another volume: neither converted nor reported as protected.
        let other = nearest_device(&root).map(|d| d + 1);
        assert_eq!(
            explain(&root.join("doc.txt"), &config, other),
            Decision::OtherVolume { entry: idx(&root) }
        );
        assert_eq!(
            explain(&root.join(".git"), &config, other),
            Decision::OtherVolume { entry: idx(&root) }
        );
        assert_eq!(
            explain(&ex.join("x"), &config, other),
            Decision::Excluded { entry: idx(&ex) }
        );
    }

    /// An exclude without its folder decides before the protect patterns, as it does
    /// once its folder exists.
    #[test]
    fn explain_judges_missing_excludes_before_patterns() {
        let temp = TempDir::new().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let gone = root.join("gone");
        let mut config = Config {
            paths: vec![
                PathEntry::new(root.clone(), Watch),
                PathEntry::new(gone.clone(), Exclude),
            ],
            protect: vec![ProtectPattern::new(".*")],
        };
        config.refresh_statuses();
        let idx = |config: &Config, p: &Path| {
            config
                .paths
                .iter()
                .position(|e| e.raw == p.to_string_lossy())
                .unwrap()
        };
        let hidden = gone.join(".hidden");
        let excluded = Decision::Excluded {
            entry: idx(&config, &gone),
        };
        assert_eq!(explain(&hidden, &config, None), excluded);
        let other = nearest_device(&root).map(|d| d + 1);
        assert_eq!(explain(&hidden, &config, other), excluded);
        assert_eq!(
            explain(&root.join(".hidden"), &config, None),
            Decision::Protected {
                entry: idx(&config, &root),
                pattern: ".*".into()
            }
        );

        fs::create_dir(&gone).unwrap();
        config.refresh_statuses();
        assert_eq!(
            explain(&hidden, &config, None),
            Decision::Excluded {
                entry: idx(&config, &gone)
            }
        );
    }

    #[test]
    fn explain_numbers_entries_as_listed() {
        let temp = TempDir::new().unwrap();
        let dir = fs::canonicalize(temp.path()).unwrap();
        fs::create_dir(dir.join("a")).unwrap();
        fs::create_dir(dir.join("b")).unwrap();
        let mut config = Config {
            paths: vec![
                PathEntry::new(dir.join("b"), Watch),
                PathEntry::new(dir.join("a"), Watch),
                // Not active, and listed first: active entries are numbered as listed.
                PathEntry::from_raw("/nonexistent/0".into(), Watch),
            ],
            protect: Vec::new(),
        };
        config.refresh_statuses();
        assert_eq!(config.paths[0].raw, "/nonexistent/0");
        assert_eq!(
            explain(&dir.join("b/x"), &config, None),
            Decision::Convert { entry: 2 }
        );
        assert_eq!(
            explain(&dir, &config, None),
            Decision::ContainsEntryPath { entry: 1 }
        );
    }

    #[test]
    fn watch_does_not_reach_into_other_volumes() {
        let mut config = Config {
            paths: vec![PathEntry::from_raw("/".into(), Watch)],
            protect: Vec::new(),
        };
        config.refresh_statuses();
        let entries = config.active_entries();
        let root = &entries[0];
        // `/dev` is a separate file system on macOS.
        assert!(!on_entry_volume(Path::new("/dev"), root));
        assert!(on_entry_volume(Path::new("/bin"), root));
        // Unreadable: left to the rename, which finds it gone.
        assert!(on_entry_volume(Path::new("/nonexistent-nfd2nfc/x"), root));
        let none = ProtectRules::empty();
        assert!(should_convert(Path::new("/dev/null"), &entries, &none));
        assert!(!should_convert_on_disk(
            Path::new("/dev/null"),
            &entries,
            &none
        ));
        assert_eq!(
            explain(
                Path::new("/dev/null"),
                &config,
                nearest_device(Path::new("/dev/null"))
            ),
            Decision::OtherVolume { entry: 0 }
        );
    }

    /// A missing exclude typed with the `/System/Volumes/Data` prefix stands for the
    /// short form, which events use.
    #[test]
    fn missing_exclude_in_long_form_uses_the_short_form() {
        let temp = TempDir::new().unwrap();
        let short = fs::canonicalize(temp.path()).unwrap();
        let long = Path::new("/System/Volumes/Data").join(short.strip_prefix("/").unwrap());
        if !long.exists() {
            return;
        }
        let entry = PathEntry::new(long.join("missing"), Exclude);
        assert_eq!(entry.canonical, None);
        assert_eq!(entry.missing_path, Some(short.join("missing")));
        assert_eq!(
            resolve_check_path(&long.join("missing/x").to_string_lossy()),
            short.join("missing/x")
        );
    }

    #[test]
    fn check_paths_keep_the_last_component() {
        use std::os::unix::fs::symlink;
        let temp = TempDir::new().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let target = root.join("target");
        fs::create_dir(&target).unwrap();
        symlink(&target, root.join("link")).unwrap();
        let raw = temp.path().join("link");
        assert_eq!(
            resolve_check_path(&raw.to_string_lossy()),
            root.join("link")
        );
        assert_eq!(
            resolve_check_path(&temp.path().join("missing/x").to_string_lossy()),
            root.join("missing/x")
        );
        // `..` at the end means the folder it leads to.
        assert_eq!(
            resolve_check_path(&temp.path().join("target/..").to_string_lossy()),
            root
        );
        // So do `/` and `/.` at the end: through a symlink too.
        for end in ["/", "/."] {
            assert_eq!(
                resolve_check_path(&format!("{}{end}", raw.display())),
                target,
                "{end}"
            );
        }
        assert_eq!(
            resolve_check_path(&format!("{}/missing/", temp.path().display())),
            root.join("missing")
        );
        // No folder there: the link itself.
        fs::write(root.join("file"), "").unwrap();
        symlink(root.join("file"), root.join("flink")).unwrap();
        symlink(root.join("nowhere"), root.join("dangling")).unwrap();
        for name in ["flink", "dangling"] {
            for end in ["/", "/."] {
                assert_eq!(
                    resolve_check_path(&format!("{}/{name}{end}", temp.path().display())),
                    root.join(name),
                    "{name}{end}"
                );
            }
        }
    }

    #[test]
    fn protect_patterns_block_conversion() {
        let entries = vec![active("/w", Watch)];
        let r = rules(&["*.app", ".*"]);
        assert!(!should_convert(Path::new("/w/Foo.app/x"), &entries, &r));
        assert!(!should_convert(Path::new("/w/.git/x"), &entries, &r));
        assert!(should_convert(Path::new("/w/docs/x"), &entries, &r));
    }

    // --- parsing ---

    #[test]
    fn parses_new_format() {
        let (config, version) = parse_config_text(
            r#"
protect_patterns = ["*.app"]

[[paths]]
path = "/nonexistent/a"
action = "watch_top_level"
"#,
        )
        .unwrap();
        assert_eq!(version, 3);
        assert_eq!(config.protect.len(), 1);
        assert_eq!(config.paths[0].action, WatchTopLevel);
    }

    #[test]
    fn missing_protect_patterns_uses_defaults() {
        let (config, _) = parse_config_text("").unwrap();
        assert_eq!(config.protect.len(), DEFAULT_PROTECT_PATTERNS.len());
        let (config, _) = parse_config_text("protect_patterns = []").unwrap();
        assert!(config.protect.is_empty());
    }

    #[test]
    fn loading_validates_like_a_refresh() {
        let temp = TempDir::new().unwrap();
        let dir = fs::canonicalize(temp.path()).unwrap();
        fs::create_dir(dir.join("Sub")).unwrap();
        let d = dir.display();
        let text = format!(
            "protect_patterns = [\"*.APP\", \"{d}/sub\", \"{d}/Sub/\", \"/nonexistent/p\", \"~/Library\", \"a/b\", \".*\"]\n\
             [[paths]]\npath = \"{d}/Sub\"\naction = \"watch\"\n\
             [[paths]]\npath = \"{d}\"\naction = \"watch\"\n\
             [[paths]]\npath = \"/nonexistent/x\"\naction = \"exclude\"\n"
        );
        let summary = |c: &Config| {
            let paths: Vec<String> = c.paths.iter().map(|e| format!("{e:?}")).collect();
            let patterns: Vec<String> = c
                .protect
                .iter()
                .map(|p| format!("{} {:?} {:?}", p.raw, p.kind, p.status))
                .collect();
            (paths, patterns, c.watch_protect_rules().keys())
        };
        for text in [
            text.as_str(),
            "[[paths]]\npath = \"/tmp\"\naction = \"watch\"\n",
        ] {
            let (loaded, _) = parse_config_text(text).unwrap();
            let mut refreshed = loaded.clone();
            refreshed.refresh_statuses();
            assert_eq!(summary(&loaded), summary(&refreshed));
        }
        let (defaults, _) = parse_config_text("").unwrap();
        let fresh = Config::default();
        assert_eq!(summary(&defaults), summary(&fresh));
    }

    #[test]
    fn v2_duplicate_paths_keep_only_the_applied_entry() {
        use std::os::unix::fs::symlink;
        let temp = TempDir::new().unwrap();
        let dir = fs::canonicalize(temp.path()).unwrap();
        fs::create_dir(dir.join("Real")).unwrap();
        fs::create_dir(dir.join("Top")).unwrap();
        symlink(dir.join("Real"), dir.join("Link")).unwrap();
        let entry = |path: &str, action: &str, mode: &str| {
            format!(
                "[[paths]]\npath = \"{}/{path}\"\naction = \"{action}\"\nmode = \"{mode}\"\n\n",
                dir.display()
            )
        };
        let text = [
            // One folder by two names: the first entry's action (ignore) won in 2.x.
            entry("Real", "ignore", "recursive"),
            entry("Link", "watch", "recursive"),
            // One folder by two spellings: of the watch entries, the recursive one.
            entry("Top", "watch", "children"),
            entry("./Top/", "watch", "recursive"),
            entry("Top", "ignore", "recursive"),
        ]
        .concat();
        let (config, version) = parse_config_text(&text).unwrap();
        assert_eq!(version, 2);
        let paths: Vec<(String, PathAction, PathStatus)> = config
            .paths
            .iter()
            .map(|e| (e.raw.clone(), e.action, e.status))
            .collect();
        let raw = |name: &str| format!("{}/{name}", dir.display());
        assert_eq!(
            paths,
            [
                (raw("Real"), Exclude, PathStatus::Active),
                (raw("./Top/"), Watch, PathStatus::Active),
            ]
        );
        let none = ProtectRules::empty();
        let active = config.active_entries();
        assert!(!should_convert(&dir.join("Real/x"), &active, &none));
        assert!(should_convert(&dir.join("Top/a/b"), &active, &none));
    }

    #[test]
    fn misplaced_protect_patterns_is_an_error() {
        let result = parse_config_text(
            r#"
[[paths]]
path = "/a"
action = "watch"
protect_patterns = ["*.app"]
"#,
        );
        assert!(matches!(result, Err(ConfigError::Parse(_))));
    }

    #[test]
    fn parses_legacy_format() {
        let (config, version) = parse_config_text(
            r#"
[[paths]]
path = "/nonexistent/a"
action = "watch"
mode = "recursive"

[[paths]]
path = "/nonexistent/b"
action = "watch"
mode = "children"

[[paths]]
path = "/nonexistent/c"
action = "ignore"
mode = "recursive"
extra = "allowed in 2.x"
"#,
        )
        .unwrap();
        assert_eq!(version, 2);
        let actions: Vec<PathAction> = config.paths.iter().map(|p| p.action).collect();
        assert_eq!(actions, vec![Watch, WatchTopLevel, Exclude]);
        assert_eq!(config.protect.len(), DEFAULT_PROTECT_PATTERNS.len());
    }

    #[test]
    fn legacy_error_is_reported_for_legacy_files() {
        let err = parse_config_text(
            r#"
[[paths]]
path = "/a"
action = "watch"
mode = "bogus"
"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("bogus"), "{}", err);
    }

    #[test]
    fn invalid_pattern_is_kept() {
        let (config, _) = parse_config_text(r#"protect_patterns = ["foo/bar"]"#).unwrap();
        assert!(matches!(
            config.protect[0].status,
            PatternStatus::Invalid(_)
        ));
        assert!(config.to_toml_string().contains("\"foo/bar\""));
    }

    // --- saving ---

    #[test]
    fn writes_expected_format() {
        let config = Config {
            paths: vec![
                PathEntry::from_raw("/nonexistent/b".into(), Exclude),
                PathEntry::from_raw("/nonexistent/a".into(), Watch),
            ],
            protect: vec![ProtectPattern::new("*.app"), ProtectPattern::new("/opt")],
        };
        assert_eq!(
            config.to_toml_string(),
            r#"config_version = 3

protect_patterns = [
    "/opt",
    "*.app",
]

[[paths]]
path = "/nonexistent/a"
action = "watch"

[[paths]]
path = "/nonexistent/b"
action = "exclude"
"#
        );
        let empty = Config {
            paths: vec![],
            protect: vec![],
        };
        assert_eq!(
            empty.to_toml_string(),
            "config_version = 3\n\nprotect_patterns = []\n"
        );
    }

    #[test]
    fn round_trips_special_characters() {
        let tricky = "/nonexistent/한글 \"quoted\" back\\slash\ttab";
        let config = Config {
            paths: vec![PathEntry::from_raw(tricky.into(), WatchTopLevel)],
            protect: vec![
                ProtectPattern::new("따옴표\"*"),
                ProtectPattern::new("a\u{7f}b"),
            ],
        };
        let (parsed, version) = parse_config_text(&config.to_toml_string()).unwrap();
        assert_eq!(version, CURRENT_VERSION);
        assert_eq!(parsed.paths[0].raw, tricky);
        assert_eq!(parsed.paths[0].action, WatchTopLevel);
        let mut raws: Vec<String> = parsed.protect.iter().map(|p| p.raw.clone()).collect();
        raws.sort();
        let mut expected = vec!["따옴표\"*".to_string(), "a\u{7f}b".to_string()];
        expected.sort();
        assert_eq!(raws, expected);
    }

    #[test]
    fn migrates_legacy_file_with_backup() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("config.toml");
        let legacy =
            "[[paths]]\npath = \"/nonexistent/a\"\naction = \"ignore\"\nmode = \"recursive\"\n";
        fs::write(&path, legacy).unwrap();

        let migration = migrate_config_at(&path).unwrap().unwrap();
        assert_eq!(migration.from, 2);
        assert_eq!(migration.backup, temp.path().join("config.toml.v2.bak"));
        assert_eq!(fs::read_to_string(&migration.backup).unwrap(), legacy);

        let (config, version) = parse_config_text(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(version, CURRENT_VERSION);
        assert_eq!(config.paths[0].action, Exclude);
        assert_eq!(config.protect.len(), DEFAULT_PROTECT_PATTERNS.len());

        // Already migrated: nothing to do.
        assert!(migrate_config_at(&path).unwrap().is_none());

        // A second legacy file does not overwrite the first backup.
        fs::write(&path, legacy).unwrap();
        let again = migrate_config_at(&path).unwrap().unwrap();
        assert_eq!(again.backup, temp.path().join("config.toml.v2.bak.1"));
    }

    #[test]
    fn unversioned_and_broken_files_are_not_migrated() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("config.toml");
        assert!(migrate_config_at(&path).unwrap().is_none());

        let unversioned = "[[paths]]\npath = \"/nonexistent/a\"\naction = \"watch\"\n";
        fs::write(&path, unversioned).unwrap();
        assert!(migrate_config_at(&path).unwrap().is_none());
        assert_eq!(fs::read_to_string(&path).unwrap(), unversioned);

        fs::write(&path, "config_version = 99\n").unwrap();
        assert!(migrate_config_at(&path).unwrap().is_none());
    }

    #[test]
    fn write_file_atomic_replaces_in_place() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new().unwrap();
        let dir = temp.path();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;

        // Created, with its folder.
        let new = dir.join("a/b/file.plist");
        write_file_atomic(&new, "one").unwrap();
        assert_eq!(fs::read_to_string(&new).unwrap(), "one");

        // Replaced, keeping its permissions.
        fs::set_permissions(&new, fs::Permissions::from_mode(0o600)).unwrap();
        write_file_atomic(&new, "two").unwrap();
        assert_eq!(fs::read_to_string(&new).unwrap(), "two");
        assert_eq!(mode(&new), 0o600);

        // A symlink stays a symlink; its target is replaced.
        let link = dir.join("link.plist");
        std::os::unix::fs::symlink(&new, &link).unwrap();
        write_file_atomic(&link, "three").unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&new).unwrap(), "three");

        // A read-only file is refused and left as it is.
        let ro = dir.join("ro.plist");
        fs::write(&ro, "old").unwrap();
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o444)).unwrap();
        let err = write_file_atomic(&ro, "new").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read_to_string(&ro).unwrap(), "old");

        // No temporary files are left behind.
        for d in [dir.to_path_buf(), dir.join("a/b")] {
            for e in fs::read_dir(&d).unwrap() {
                let name = e.unwrap().file_name();
                assert!(!name.to_string_lossy().ends_with(".tmp"), "{name:?}");
            }
        }
    }

    /// Manual conversions get the saved patterns, the defaults without a file, and an
    /// error (never the defaults) when the file cannot be read; a target inside an
    /// active watch folder is judged from that folder.
    #[test]
    fn load_protect_rules_needs_a_readable_config() {
        let temp = TempDir::new().unwrap();
        let root = Path::new("/r");
        let path = temp.path().join("config.toml");

        let rules = load_protect_rules_from(&path).unwrap();
        assert!(rules.check(root, &root.join(".x")).is_some());

        fs::write(
            &path,
            "config_version = 3\nprotect_patterns = [\"*.foo\"]\n",
        )
        .unwrap();
        let rules = load_protect_rules_from(&path).unwrap();
        assert!(rules.check(root, &root.join("a.foo")).is_some());
        assert!(rules.check(root, &root.join(".x")).is_none());

        // A watched folder inside a protected one: what lies in it is judged from it.
        let watched = fs::canonicalize(temp.path()).unwrap().join("in.foo");
        fs::create_dir(&watched).unwrap();
        let target = watched.join("x");
        assert!(rules.protecting(&target, TargetScope::Recursive).is_some());
        let with_action = |action: &str| {
            fs::write(
                &path,
                format!(
                    "config_version = 3\nprotect_patterns = [\"*.foo\"]\n\n[[paths]]\npath = \"{}\"\naction = \"{action}\"\n",
                    watched.display()
                ),
            )
            .unwrap();
            load_protect_rules_from(&path).unwrap()
        };
        let rules = with_action("watch");
        assert!(rules.protecting(&target, TargetScope::Recursive).is_none());
        assert!(rules.protecting(&watched, TargetScope::Name).is_some());

        // A `watch_top_level` folder judges only the items directly in it.
        let rules = with_action("watch_top_level");
        assert!(rules.protecting(&target, TargetScope::Name).is_none());
        assert!(rules.protecting(&watched, TargetScope::TopLevel).is_none());
        assert!(
            rules
                .protecting(&target.join("y"), TargetScope::Name)
                .is_some()
        );
        assert!(rules.protecting(&watched, TargetScope::Recursive).is_some());

        fs::write(&path, "garbage = [").unwrap();
        let err = load_protect_rules_from(&path).unwrap_err();
        assert!(matches!(err, ConfigError::Parse(_)));
        // One line, with where the error is.
        assert_eq!(
            err.describe(),
            "Config file format is invalid (Parse error at line 1, column 12: unclosed array, expected `]`)"
        );
        fs::write(&path, "[[paths]]\npath = 3\naction = \"watch\"\n").unwrap();
        let err = load_protect_rules_from(&path).unwrap_err();
        assert!(!err.describe().contains('\n'), "{}", err.describe());

        fs::write(&path, "config_version = 99\n").unwrap();
        assert!(matches!(
            load_protect_rules_from(&path),
            Err(ConfigError::TooNew(99))
        ));
    }

    #[test]
    fn newer_config_is_never_overwritten() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("config.toml");
        fs::write(&path, "config_version = 99\n").unwrap();

        let (_, err) = load_config_from(&path);
        assert!(matches!(err, Some(ConfigError::TooNew(99))));
        assert!(matches!(
            Config::default().save_to_file(&path),
            Err(ConfigError::TooNew(99))
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), "config_version = 99\n");

        // Also when it no longer parses, or its version is out of range.
        for text in [
            "config_version = 4\nx = 1\nx = 2\n",
            "config_version = 99999999999\n",
        ] {
            fs::write(&path, text).unwrap();
            assert!(matches!(
                load_config_from(&path).1,
                Some(ConfigError::TooNew(_))
            ));
            assert!(matches!(
                Config::default().save_to_file(&path),
                Err(ConfigError::TooNew(_))
            ));
            assert!(migrate_config_at(&path).unwrap().is_none());
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
            assert_eq!(file_names(temp.path()), vec!["config.toml"]);
        }

        // A version that is not a whole number does not make a broken file newer: it
        // is replaced, with a backup.
        let text = "config_version = 4.0\nbad =\n";
        fs::write(&path, text).unwrap();
        assert!(matches!(
            load_config_from(&path).1,
            Some(ConfigError::Parse(_))
        ));
        Config::default().save_to_file(&path).unwrap();
        assert_eq!(
            fs::read_to_string(temp.path().join("config.toml.invalid.bak")).unwrap(),
            text
        );
    }

    #[test]
    fn saving_over_older_file_keeps_a_version_backup() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("config.toml");
        let legacy =
            "[[paths]]\npath = \"/nonexistent/a\"\naction = \"watch\"\nmode = \"recursive\"\n";
        fs::write(&path, legacy).unwrap();

        Config::default().save_to_file(&path).unwrap();
        let backup = temp.path().join("config.toml.v2.bak");
        assert_eq!(fs::read_to_string(backup).unwrap(), legacy);
    }

    #[test]
    fn saving_keeps_symlink_and_permissions() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = TempDir::new().unwrap();
        let real = temp.path().join("dotfiles-config.toml");
        fs::write(&real, "").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        let link = temp.path().join("config.toml");
        symlink(&real, &link).unwrap();

        Config::default().save_to_file(&link).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let mode = fs::metadata(&real).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(
            fs::read_to_string(&real)
                .unwrap()
                .starts_with("config_version = 3")
        );
        // No temporary files are left behind.
        let leftovers: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn saving_through_a_dangling_symlink_creates_its_target() {
        use std::os::unix::fs::symlink;
        let temp = TempDir::new().unwrap();
        fs::create_dir(temp.path().join("dotfiles")).unwrap();
        let link = temp.path().join("config.toml");
        symlink("dotfiles/nfd2nfc.toml", &link).unwrap();

        Config::default().save_to_file(&link).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let real = temp.path().join("dotfiles").join("nfd2nfc.toml");
        assert!(
            fs::read_to_string(&real)
                .unwrap()
                .starts_with("config_version = 3")
        );
        assert_eq!(
            file_names(&temp.path().join("dotfiles")),
            vec!["nfd2nfc.toml"]
        );
    }

    #[test]
    fn saving_over_invalid_file_keeps_a_backup() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("config.toml");
        fs::write(&path, "this is not toml [[").unwrap();

        Config::default().save_to_file(&path).unwrap();
        let backup = temp.path().join("config.toml.invalid.bak");
        assert_eq!(fs::read_to_string(backup).unwrap(), "this is not toml [[");
        assert!(parse_config_text(&fs::read_to_string(&path).unwrap()).is_ok());
    }

    fn is_root() -> bool {
        // SAFETY: plain system call.
        unsafe { libc::geteuid() == 0 }
    }

    fn file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn save_refuses_unreadable_file() {
        use std::os::unix::fs::PermissionsExt;
        if is_root() {
            return;
        }
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("config.toml");
        fs::write(&path, "config_version = 99\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(matches!(
            Config::default().save_to_file(&path),
            Err(ConfigError::Io(_))
        ));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "config_version = 99\n");
        assert_eq!(file_names(temp.path()), vec!["config.toml"]);
    }

    #[test]
    fn save_backs_up_non_utf8_file_as_invalid() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("config.toml");
        let junk = b"config_version = 3\n\xff\xfe".to_vec();
        fs::write(&path, &junk).unwrap();
        Config::default().save_to_file(&path).unwrap();
        assert_eq!(
            fs::read(temp.path().join("config.toml.invalid.bak")).unwrap(),
            junk
        );
        assert!(parse_config_text(&fs::read_to_string(&path).unwrap()).is_ok());
    }

    #[test]
    fn save_refuses_read_only_file() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("config.toml");
        let legacy =
            "[[paths]]\npath = \"/nonexistent/a\"\naction = \"watch\"\nmode = \"recursive\"\n";
        fs::write(&path, legacy).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        assert!(Config::default().save_to_file(&path).is_err());
        assert!(migrate_config_at(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), legacy);
        // Neither left a backup behind.
        assert_eq!(file_names(temp.path()), vec!["config.toml"]);
    }

    #[test]
    fn save_refuses_file_not_writable_by_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("config.toml");
        let legacy =
            "[[paths]]\npath = \"/nonexistent/a\"\naction = \"watch\"\nmode = \"recursive\"\n";
        fs::write(&path, legacy).unwrap();
        // Group-writable, so not read-only to `Permissions::readonly`, but its owner may
        // not write it: refused by the mode bit (root too) and by `access`.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o464)).unwrap();
        let err = Config::default().save_to_file(&path).unwrap_err();
        assert!(err.to_string().contains("is not writable"), "{err}");
        assert!(migrate_config_at(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), legacy);
        assert_eq!(file_names(temp.path()), vec!["config.toml"]);
    }

    #[test]
    fn owner_write_bit() {
        for (mode, allowed) in [
            (0o464, false),
            (0o444, false),
            (0o064, false),
            (0o644, true),
        ] {
            assert_eq!(owner_may_write(mode), allowed, "{mode:o}");
        }
    }

    #[test]
    fn may_replace_needs_the_owner_write_bit() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("config.toml");
        fs::write(&path, "").unwrap();
        for (mode, allowed) in [
            (0o464, false),
            (0o444, false),
            (0o064, false),
            (0o644, true),
        ] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            let meta = fs::metadata(&path).unwrap();
            assert_eq!(may_replace(&path, &meta), allowed, "{mode:o}");
        }
    }

    #[test]
    fn migrate_write_failure_leaves_no_backup() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        if is_root() {
            return;
        }
        let temp = TempDir::new().unwrap();
        let locked = temp.path().join("locked");
        fs::create_dir(&locked).unwrap();
        let real = locked.join("config.toml");
        let legacy =
            "[[paths]]\npath = \"/nonexistent/a\"\naction = \"watch\"\nmode = \"recursive\"\n";
        fs::write(&real, legacy).unwrap();
        // The file can be written, but no new file can be made next to it.
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        let link = temp.path().join("config.toml");
        symlink(&real, &link).unwrap();

        let result = migrate_config_at(&link);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&real).unwrap(), legacy);
        assert_eq!(file_names(temp.path()), vec!["config.toml", "locked"]);
        assert_eq!(file_names(&locked), vec!["config.toml"]);
    }

    #[test]
    fn find_path_and_pattern() {
        let config = Config {
            paths: vec![PathEntry::from_raw("/nonexistent/a".into(), Watch)],
            protect: vec![ProtectPattern::new("*.app")],
        };
        assert_eq!(config.find_path("/nonexistent/a"), Some(0));
        assert_eq!(config.find_path("/nonexistent/b"), None);
        assert_eq!(config.find_pattern("*.APP", None), Some(0));
        assert_eq!(config.find_pattern("*.app", Some(0)), None);
    }
}
