//! Protect patterns: names and paths that must never be renamed.
//!
//! A pattern is either a *name pattern* (no `/`, supports `*` and `?`) that matches
//! any single path component, or a *path pattern* (starts with `/`, `~/`, or is `~`)
//! that matches an exact path and everything inside it.
//!
//! Patterns are judged below a root: the watcher judges below each watched folder,
//! so a folder inside a protected location can still be watched. A manual conversion
//! with Protect on refuses a target that is protected or inside a protected location
//! (see [`ProtectRules::protecting`]), judged from the watched folder whose entry
//! decides it for the watcher, or from `/`.

use crate::utils::{expand_tilde, prefer_firmlink_path};
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

/// Patterns written to new and migrated configs.
pub const DEFAULT_PROTECT_PATTERNS: [&str; 16] = [
    "~/Library",
    "/Applications",
    "/Library",
    "/System",
    "/opt",
    "/private",
    "/usr",
    ".*",
    "*.app",
    "*.photoslibrary",
    "*.musiclibrary",
    "*.tvlibrary",
    "*.imovielibrary",
    "*.fcpbundle",
    "*.logicx",
    "*.band",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatternKind {
    Name,
    Path,
}

impl PatternKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            PatternKind::Name => "name",
            PatternKind::Path => "path",
        }
    }

    /// Capitalized label for the TUI.
    pub fn label(&self) -> &'static str {
        match self {
            PatternKind::Name => "Name",
            PatternKind::Path => "Path",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatternError {
    Empty,
    SlashInName,
    /// A name pattern ending with `/`: it would read as "folders only", which
    /// patterns do not tell apart (a name covers files and folders alike).
    TrailingSlashInName,
    WildcardInPath,
    DotName,
    RootPath,
}

impl fmt::Display for PatternError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let msg = match self {
            PatternError::Empty => "Pattern is empty",
            PatternError::SlashInName => "Paths must start with / or ~/",
            PatternError::TrailingSlashInName => "Name patterns cannot end with /",
            PatternError::WildcardInPath => "Wildcards are only allowed in name patterns",
            PatternError::DotName => "\".\" and \"..\" are not valid names",
            PatternError::RootPath => "Cannot protect the root folder",
        };
        f.write_str(msg)
    }
}

impl std::error::Error for PatternError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatternStatus {
    Active,
    NotFound,
    Duplicate,
    Invalid(PatternError),
}

impl PatternStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            PatternStatus::Active => "Active",
            PatternStatus::NotFound => "Not found",
            PatternStatus::Duplicate => "Duplicate",
            PatternStatus::Invalid(_) => "Invalid",
        }
    }

    pub fn symbol(&self) -> &'static str {
        match self {
            PatternStatus::Active => "✓",
            PatternStatus::NotFound => "!",
            PatternStatus::Duplicate => "~",
            PatternStatus::Invalid(_) => "✗",
        }
    }
}

/// Trim whitespace and trailing slashes (except for a lone `/`). Only a path
/// pattern can end with `/` (see [`validate_pattern`]).
fn clean_input(raw: &str) -> &str {
    let mut s = raw.trim();
    while s.len() > 1 && s.ends_with('/') {
        s = &s[..s.len() - 1];
    }
    s
}

fn is_path_form(s: &str) -> bool {
    s.starts_with('/') || s == "~" || s.starts_with("~/")
}

/// Validate a pattern typed by the user and return its kind.
pub fn validate_pattern(raw: &str) -> Result<PatternKind, PatternError> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(PatternError::Empty);
    }
    if is_path_form(s) {
        // A path names the same folder with or without a trailing `/`.
        let s = clean_input(s);
        if s == "/" {
            return Err(PatternError::RootPath);
        }
        if s.contains(['*', '?']) {
            return Err(PatternError::WildcardInPath);
        }
        Ok(PatternKind::Path)
    } else {
        // A slash before the last name makes it a path that does not start with
        // `/` or `~/`, which that error tells; a trailing one alone does not.
        if s.trim_end_matches('/').contains('/') {
            return Err(PatternError::SlashInName);
        }
        if s.ends_with('/') {
            return Err(PatternError::TrailingSlashInName);
        }
        if s == "." || s == ".." {
            return Err(PatternError::DotName);
        }
        Ok(PatternKind::Name)
    }
}

/// Normalize a name or path component for comparison (NFC + lowercase).
pub(crate) fn norm(s: &str) -> String {
    if s.is_ascii() {
        s.to_ascii_lowercase()
    } else {
        s.nfc().collect::<String>().to_lowercase()
    }
}

/// Canonicalize the longest existing ancestor of `path` and append the remaining
/// components, so that a pattern for a path that does not exist yet still matches
/// canonical paths once it is created. Returns (resolved path, whether it exists).
///
/// Components are handled one at a time: `.` is dropped and `..` removes the last
/// component of the path built so far, which is canonical while it exists (so a
/// `..` after a symlink goes to the parent of its target, as the kernel would).
/// A path the kernel cannot resolve does not exist, even where a `..` leads back
/// into existing folders (`/a/missing/..` fails with ENOENT). The existing part is
/// given in its firmlink form (`/Users` for `/System/Volumes/Data/Users`).
pub(crate) fn resolve_path(path: &Path) -> (PathBuf, bool) {
    if let Ok(c) = fs::canonicalize(path) {
        return (prefer_firmlink_path(c), true);
    }
    // `base`: the canonical folder reached so far (it exists). `tail`: the
    // components from the first one that does not exist on.
    let mut base = PathBuf::new();
    let mut tail = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => base.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !tail.pop() {
                    base.pop();
                }
            }
            Component::Normal(name) if tail.as_os_str().is_empty() => {
                match fs::canonicalize(base.join(name)) {
                    Ok(c) => base = c,
                    Err(_) => tail.push(name),
                }
            }
            Component::Normal(name) => tail.push(name),
        }
    }
    // Shortened only now: a `..` after a long-form path stays on the data volume
    // (`/System/Volumes/Data/Users/..` is `/System/Volumes/Data`, not `/`).
    let mut out = prefer_firmlink_path(base);
    if !tail.as_os_str().is_empty() {
        out.push(&tail);
    }
    (out, false)
}

/// Split a path into normalized components (root and `.` components are dropped).
pub(crate) fn path_key(path: &Path) -> Vec<String> {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(norm(&s.to_string_lossy())),
            _ => None,
        })
        .collect()
}

/// Match `name` against a pattern supporting `*` (any run) and `?` (one char).
fn wildcard_match(pat: &[char], name: &[char]) -> bool {
    let (mut p, mut i) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut mark = 0usize;
    while i < name.len() {
        // `*` first: a literal `*` in the name must not use up the pattern's `*`.
        if p < pat.len() && pat[p] == '*' {
            star = Some(p);
            mark = i;
            p += 1;
        } else if p < pat.len() && (pat[p] == '?' || pat[p] == name[i]) {
            p += 1;
            i += 1;
        } else if let Some(sp) = star {
            p = sp + 1;
            mark += 1;
            i = mark;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == '*' {
        p += 1;
    }
    p == pat.len()
}

#[derive(Debug, Clone)]
pub struct ProtectPattern {
    /// Pattern as written by the user (whitespace-trimmed).
    pub raw: String,
    /// None if the text is not a valid pattern. A path pattern that leads to the root
    /// folder keeps its kind and has status `Invalid(RootPath)` (see [`Self::valid_kind`]).
    pub kind: Option<PatternKind>,
    pub status: PatternStatus,
    /// Normalized comparison key: one element for names, path components for paths.
    key: Vec<String>,
    /// The path a path pattern stands for (existing part resolved).
    resolved: Option<PathBuf>,
    /// Stable display order key (independent of filesystem state, so it is set when
    /// the pattern is parsed).
    sort_key: String,
}

impl ProtectPattern {
    /// Build a pattern from user or file input. Never fails: invalid input is kept
    /// with an `Invalid` status so it can be shown and fixed.
    pub fn new(raw: &str) -> Self {
        let mut pattern = Self::parse(raw);
        pattern.refresh();
        pattern
    }

    /// [`Self::new`] without looking at the file system: no pattern has a key yet
    /// (names included), so none matches anything until [`refresh_pattern_statuses`]
    /// has run on it; a valid pattern is Active until then.
    pub(crate) fn parse(raw: &str) -> Self {
        let raw = raw.trim().to_string();
        let cleaned = clean_input(&raw);
        let (kind, status) = match validate_pattern(&raw) {
            Ok(kind) => (Some(kind), PatternStatus::Active),
            Err(e) => (None, PatternStatus::Invalid(e)),
        };
        let sort_key = match kind {
            Some(PatternKind::Name) => norm(cleaned),
            Some(PatternKind::Path) => norm(&expand_tilde(cleaned).to_string_lossy()),
            None => norm(&raw),
        };
        Self {
            sort_key,
            raw,
            kind,
            status,
            key: Vec::new(),
            resolved: None,
        }
    }

    /// Recompute the comparison key and existence status from the filesystem.
    fn refresh(&mut self) {
        let cleaned = clean_input(&self.raw).to_string();
        match self.kind {
            Some(PatternKind::Name) => {
                self.key = vec![norm(&cleaned)];
                self.status = PatternStatus::Active;
            }
            Some(PatternKind::Path) => {
                let (resolved, exists) = resolve_path(&expand_tilde(&cleaned));
                self.key = path_key(&resolved);
                self.resolved = Some(resolved);
                self.status = if self.key.is_empty() {
                    // Leads to the root folder ("/Users/.."): it would protect
                    // everything a manual conversion is judged on from `/`, and
                    // nothing below a watched folder. Rejected like "/".
                    PatternStatus::Invalid(PatternError::RootPath)
                } else if exists {
                    PatternStatus::Active
                } else {
                    PatternStatus::NotFound
                };
            }
            None => {}
        }
    }

    /// The kind, or `None` while the pattern is invalid (also a path pattern that
    /// leads to the root folder).
    pub fn valid_kind(&self) -> Option<PatternKind> {
        match self.status {
            PatternStatus::Invalid(_) => None,
            _ => self.kind,
        }
    }

    /// Whether two patterns protect the same thing (falls back to raw text when invalid).
    pub fn same_as(&self, other: &ProtectPattern) -> bool {
        match (self.valid_kind(), other.valid_kind()) {
            (Some(a), Some(b)) => a == b && self.key == other.key,
            (None, None) => self.raw == other.raw,
            _ => false,
        }
    }

    fn sort_group(&self) -> u8 {
        match self.kind {
            Some(PatternKind::Path) => 0,
            Some(PatternKind::Name) => 1,
            None => 2,
        }
    }
}

/// Parse the default pattern list.
pub fn default_patterns() -> Vec<ProtectPattern> {
    let mut patterns: Vec<ProtectPattern> = DEFAULT_PROTECT_PATTERNS
        .iter()
        .map(|p| ProtectPattern::parse(p))
        .collect();
    sort_patterns(&mut patterns);
    refresh_pattern_statuses(&mut patterns);
    patterns
}

/// Re-check path existence and mark duplicates (all but the first occurrence).
pub fn refresh_pattern_statuses(patterns: &mut [ProtectPattern]) {
    for p in patterns.iter_mut() {
        p.refresh();
    }
    for i in 0..patterns.len() {
        if patterns[i].valid_kind().is_none() {
            continue;
        }
        let is_dup = (0..i).any(|j| {
            patterns[j].status != PatternStatus::Duplicate && patterns[j].same_as(&patterns[i])
        });
        if is_dup {
            patterns[i].status = PatternStatus::Duplicate;
        }
    }
}

/// Sort for display and saving: path patterns, then name patterns, then patterns that
/// do not parse. Grouped by the kind found when parsing, not by the status a file
/// system check gives later, so a path pattern that leads to `/` (`/Users/..`,
/// `Invalid(RootPath)`) stays with the path patterns.
pub fn sort_patterns(patterns: &mut [ProtectPattern]) {
    patterns.sort_by(|a, b| {
        a.sort_group()
            .cmp(&b.sort_group())
            .then_with(|| a.sort_key.cmp(&b.sort_key))
    });
}

/// Compiled protect patterns used to decide whether a path may be renamed.
#[derive(Debug, Clone, Default)]
pub struct ProtectRules {
    names: Vec<(String, Vec<char>)>,
    paths: Vec<PathRule>,
    /// Watched folders a manual conversion target is judged from; see
    /// [`ProtectRules::protecting`]. Not used by `check`.
    watch_roots: Vec<WatchRoot>,
}

/// Why a manual conversion target is protected: the pattern, and whether it matches
/// a folder the target lies in (`inside`) rather than the target itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Protection<'a> {
    pub pattern: &'a str,
    pub inside: bool,
}

/// What a manual conversion works on, as its protection is judged
/// ([`ProtectRules::protecting`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetScope {
    /// The target's own name.
    Name,
    /// The names of the items directly in the target folder.
    TopLevel,
    /// Everything below the target folder.
    Recursive,
}

/// A watched folder (key as built by `path_key`), and whether only the items
/// directly in it are watched (`watch_top_level`).
#[derive(Debug, Clone)]
struct WatchRoot {
    key: Vec<String>,
    top_level: bool,
}

impl WatchRoot {
    /// Whether a target (`target_key`) worked on with `scope` is judged from this
    /// folder, as the watcher judges what the folder's entry decides: below a
    /// watched folder, anything in it; below a `watch_top_level` one, only the
    /// items directly in it (their names, or the folder's own top level).
    fn judges(&self, target_key: &[String], scope: TargetScope) -> bool {
        let r = self.key.len();
        if !target_key.starts_with(&self.key) {
            return false;
        }
        match (self.top_level, scope) {
            (false, TargetScope::Name) => target_key.len() > r,
            (false, _) => true,
            (true, TargetScope::Name) => target_key.len() == r + 1,
            (true, TargetScope::TopLevel) => target_key.len() == r,
            (true, TargetScope::Recursive) => false,
        }
    }
}

#[derive(Debug, Clone)]
struct PathRule {
    /// Pattern (or exclude path) as written by the user.
    raw: String,
    /// Normalized components, as built by `path_key`.
    key: Vec<String>,
    /// The path the rule stands for.
    resolved: PathBuf,
}

impl ProtectRules {
    /// Compile active and not-yet-existing patterns (invalid and duplicate ones are skipped).
    pub fn new(patterns: &[ProtectPattern]) -> Self {
        let mut rules = Self::default();
        for p in patterns {
            if !matches!(p.status, PatternStatus::Active | PatternStatus::NotFound) {
                continue;
            }
            match p.kind {
                Some(PatternKind::Name) => {
                    if let Some(k) = p.key.first() {
                        rules.names.push((p.raw.clone(), k.chars().collect()));
                    }
                }
                Some(PatternKind::Path) => rules.paths.push(PathRule {
                    raw: p.raw.clone(),
                    key: p.key.clone(),
                    resolved: p.resolved.clone().unwrap_or_default(),
                }),
                None => {}
            }
        }
        rules
    }

    /// Add folders that work like path patterns: `(raw, absolute path)` pairs, used
    /// for exclude entries without a usable folder (so they keep applying when it is
    /// created). Not validated as patterns: any absolute path is fine.
    pub fn with_excluded_paths(
        mut self,
        paths: impl IntoIterator<Item = (String, PathBuf)>,
    ) -> Self {
        for (raw, resolved) in paths {
            self.paths.push(PathRule {
                raw,
                key: path_key(&resolved),
                resolved,
            });
        }
        self
    }

    /// Add the watched folders that manual conversion targets are judged from (see
    /// [`ProtectRules::protecting`]). Paths are canonical, in firmlink form.
    pub fn with_watch_roots(self, roots: impl IntoIterator<Item = PathBuf>) -> Self {
        self.with_roots(roots, false)
    }

    /// [`ProtectRules::with_watch_roots`] for `watch_top_level` folders: they judge
    /// only the items directly in them.
    pub fn with_top_level_roots(self, roots: impl IntoIterator<Item = PathBuf>) -> Self {
        self.with_roots(roots, true)
    }

    fn with_roots(mut self, roots: impl IntoIterator<Item = PathBuf>, top_level: bool) -> Self {
        self.watch_roots
            .extend(roots.into_iter().map(|r| WatchRoot {
                key: path_key(&r),
                top_level,
            }));
        self
    }

    /// Rules that protect nothing (used when protection is turned off).
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty() && self.paths.is_empty()
    }

    /// Return the pattern that protects `path`, judged relative to `root`.
    ///
    /// Name patterns are matched against every component of `path` below `root`
    /// (including the last one). Path patterns apply only when they lie strictly
    /// inside `root` and `path` is the pattern path or inside it. Both paths are
    /// expected to be absolute and canonical.
    pub fn check(&self, root: &Path, path: &Path) -> Option<&str> {
        if self.is_empty() {
            return None;
        }
        self.check_keys(&path_key(root), &path_key(path))
    }

    /// [`ProtectRules::check`] on keys as built by `path_key`.
    fn check_keys(&self, root_key: &[String], full_key: &[String]) -> Option<&str> {
        if !full_key.starts_with(root_key) {
            return None;
        }
        if let Some(raw) = full_key[root_key.len()..]
            .iter()
            .find_map(|comp| self.normalized_name_match(comp))
        {
            return Some(raw);
        }
        (root_key.len() + 1..=full_key.len())
            .find_map(|depth| self.path_match_exact(root_key, &full_key[..depth]))
    }

    /// What protects `target` from a manual conversion (Browser, `nfd2nfc convert`)
    /// of `scope` with Protect on, judged like the watcher: from the deepest watched
    /// folder that judges it (see [`ProtectRules::with_watch_roots`]), or from `/`.
    /// A watched folder judges what lies in it: for `Name` strictly (a watched
    /// folder's own name belongs to the rule of its parent). A `watch_top_level`
    /// folder ([`ProtectRules::with_top_level_roots`]) judges only the names of the
    /// items directly in it and its own top level; deeper targets and a recursive
    /// conversion of it are judged from the folders around it. A match on a folder
    /// the target lies in is reported as `inside`.
    ///
    /// `target` is expected to be absolute and canonical (firmlink form).
    pub fn protecting(&self, target: &Path, scope: TargetScope) -> Option<Protection<'_>> {
        if self.is_empty() {
            return None;
        }
        let target_key = path_key(target);
        let root_key: &[String] = self
            .watch_roots
            .iter()
            .filter(|r| r.judges(&target_key, scope))
            .max_by_key(|r| r.key.len())
            .map_or(&[], |r| r.key.as_slice());
        let (_, parent_key) = target_key.split_last()?;
        if target_key.len() <= root_key.len() {
            return None;
        }
        if let Some(pattern) = self.check_keys(root_key, parent_key) {
            return Some(Protection {
                pattern,
                inside: true,
            });
        }
        self.check_keys(root_key, &target_key)
            .map(|pattern| Protection {
                pattern,
                inside: false,
            })
    }

    /// The name pattern matching `name` (one path component, not normalized yet).
    pub fn name_match(&self, name: &str) -> Option<&str> {
        if self.names.is_empty() {
            return None;
        }
        self.normalized_name_match(&norm(name))
    }

    fn normalized_name_match(&self, comp: &str) -> Option<&str> {
        if self.names.is_empty() {
            return None;
        }
        let chars: Vec<char> = comp.chars().collect();
        self.names
            .iter()
            .find(|(_, pat)| wildcard_match(pat, &chars))
            .map(|(raw, _)| raw.as_str())
    }

    /// The path pattern strictly inside `root_key` that is exactly `key`.
    /// Keys are normalized components as built by `path_key`.
    pub(crate) fn path_match_exact(&self, root_key: &[String], key: &[String]) -> Option<&str> {
        self.paths
            .iter()
            .map(|r| (&r.raw, &r.key))
            .find(|(_, p)| p.len() > root_key.len() && p.starts_with(root_key) && *p == key)
            .map(|(raw, _)| raw.as_str())
    }

    /// Whether a path pattern strictly inside `root_key` lies strictly below `key`,
    /// i.e. whether items below `key` may still need path-pattern checks.
    pub(crate) fn path_patterns_below(&self, root_key: &[String], key: &[String]) -> bool {
        self.paths.iter().map(|r| &r.key).any(|p| {
            p.len() > root_key.len()
                && p.len() > key.len()
                && p.starts_with(root_key)
                && p.starts_with(key)
        })
    }

    /// The compiled rules as sorted normalized keys (`n:` names, `p:` paths), for
    /// telling whether two sets of rules protect the same things.
    pub fn keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self
            .names
            .iter()
            .map(|(_, k)| format!("n:{}", k.iter().collect::<String>()))
            .chain(self.paths.iter().map(|r| format!("p:/{}", r.key.join("/"))))
            .collect();
        keys.sort();
        keys.dedup();
        keys
    }

    /// Whether any rule in `self` is missing from `newer` (something became unprotected).
    pub fn loses_any(&self, newer: &ProtectRules) -> bool {
        self.loses_name(newer) || !self.lost_paths(newer).is_empty()
    }

    /// Whether a name rule in `self` is missing from `newer`.
    pub fn loses_name(&self, newer: &ProtectRules) -> bool {
        self.names
            .iter()
            .any(|(_, k)| !newer.names.iter().any(|(_, n)| n == k))
    }

    /// Paths of the path rules in `self` that are missing from `newer`.
    pub fn lost_paths(&self, newer: &ProtectRules) -> Vec<PathBuf> {
        self.paths
            .iter()
            .filter(|r| !newer.paths.iter().any(|n| n.key == r.key))
            .map(|r| r.resolved.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::HOME_DIR;

    /// The incremental checks used by the scanner agree with `check`.
    #[test]
    fn incremental_checks_match_check() {
        let r = rules(&["*.app", ".*", "~/Library", "/w/Proj/Keep", "Ünïcode?"]);
        let home = HOME_DIR.clone();
        let roots = [PathBuf::from("/w"), home.clone()];
        let rels = [
            "a/b.txt",
            "Foo.app/x",
            ".git",
            "Proj/Keep/x",
            "Proj/Keeper",
            "Library/Mobile Documents/x",
            "deep/ünïcodeX/y",
            "deep/UNICODEz",
        ];
        for root in &roots {
            let root_key = path_key(root);
            for rel in rels {
                let path = root.join(rel);
                let expected = r.check(root, &path);
                // Walk down from the root the way the scanner does.
                let mut key = root_key.clone();
                let mut found = None;
                for comp in Path::new(rel).components() {
                    let name = comp.as_os_str().to_string_lossy();
                    key.push(norm(&name));
                    found = r
                        .name_match(&name)
                        .or_else(|| r.path_match_exact(&root_key, &key));
                    if found.is_some() {
                        break;
                    }
                }
                assert_eq!(found.is_some(), expected.is_some(), "{}", path.display());
            }
        }
    }

    #[test]
    fn detects_removed_rules() {
        let old = rules(&["*.app", "/opt"]);
        assert!(!old.loses_any(&rules(&["*.APP", "/opt", ".*"])));
        assert!(old.loses_any(&rules(&["*.app"])));
        assert!(old.loses_any(&rules(&["/opt"])));
    }

    #[test]
    fn lost_paths_and_names() {
        let old = rules(&["*.app", "/opt", "/nonexistent-nfd2nfc/x"])
            .with_excluded_paths([("/w/ex".to_string(), PathBuf::from("/w/ex"))]);
        let new = rules(&["*.APP", "/opt"]);
        assert!(!old.loses_name(&new));
        assert!(old.loses_name(&rules(&["/opt"])));
        let mut lost = old.lost_paths(&new);
        lost.sort();
        assert_eq!(
            lost,
            vec![
                PathBuf::from("/nonexistent-nfd2nfc/x"),
                PathBuf::from("/w/ex")
            ]
        );
        assert!(new.lost_paths(&old).is_empty());
        // An excluded path works like a path pattern, wildcard characters included.
        let ex = ProtectRules::empty()
            .with_excluded_paths([("/w/a?b".to_string(), PathBuf::from("/w/a?b"))]);
        assert_eq!(
            ex.check(Path::new("/w"), Path::new("/w/a?b/c")),
            Some("/w/a?b")
        );
        assert_eq!(ex.check(Path::new("/w"), Path::new("/w/axb/c")), None);
    }

    fn rules(patterns: &[&str]) -> ProtectRules {
        let ps: Vec<ProtectPattern> = patterns.iter().map(|p| ProtectPattern::new(p)).collect();
        ProtectRules::new(&ps)
    }

    /// A manual conversion target: protected itself, inside a protected location, or
    /// judged from the deepest watched folder that contains it.
    #[test]
    fn protecting_finds_the_target_or_its_location() {
        let at = |pattern| {
            Some(Protection {
                pattern,
                inside: false,
            })
        };
        let inside = |pattern| {
            Some(Protection {
                pattern,
                inside: true,
            })
        };
        let r = rules(&["*.app", "/w/Keep"]);
        let p = Path::new;
        assert_eq!(
            r.protecting(p("/w/Foo.app"), TargetScope::Recursive),
            at("*.app")
        );
        assert_eq!(
            r.protecting(p("/w/FOO.APP/x"), TargetScope::Name),
            inside("*.app")
        );
        assert_eq!(
            r.protecting(p("/w/Keep"), TargetScope::Recursive),
            at("/w/Keep")
        );
        assert_eq!(
            r.protecting(p("/w/Keep/a/b"), TargetScope::Name),
            inside("/w/Keep")
        );
        assert_eq!(r.protecting(p("/w/Keeper"), TargetScope::Recursive), None);
        assert_eq!(r.protecting(p("/"), TargetScope::Recursive), None);
        assert_eq!(r.protecting(p("/"), TargetScope::Name), None);
        assert_eq!(
            ProtectRules::empty().protecting(p("/w/Foo.app"), TargetScope::Recursive),
            None
        );

        // Inside a watched folder only what lies below it counts; the deepest wins.
        let r = rules(&["*.app", "/w/Keep"]).with_watch_roots([
            PathBuf::from("/w/Foo.app"),
            PathBuf::from("/w/Foo.app/Sub"),
            PathBuf::from("/w/Keep/In"),
        ]);
        assert_eq!(r.protecting(p("/w/Foo.app"), TargetScope::Recursive), None);
        assert_eq!(r.protecting(p("/w/Foo.app"), TargetScope::TopLevel), None);
        assert_eq!(r.protecting(p("/w/Foo.app/x"), TargetScope::Name), None);
        assert_eq!(
            r.protecting(p("/w/Foo.app/Sub/Bar.app"), TargetScope::Recursive),
            at("*.app")
        );
        assert_eq!(r.protecting(p("/w/Keep/In/x"), TargetScope::Name), None);
        assert_eq!(
            r.protecting(p("/w/Keep/Out"), TargetScope::Recursive),
            inside("/w/Keep")
        );
        // A watched folder's own name is judged from the folder it lies in.
        assert_eq!(
            r.protecting(p("/w/Foo.app"), TargetScope::Name),
            at("*.app")
        );
        assert_eq!(
            r.protecting(p("/w/Keep/In"), TargetScope::Name),
            inside("/w/Keep")
        );
        assert_eq!(r.protecting(p("/w/Foo.app/Sub"), TargetScope::Name), None);
    }

    /// A `watch_top_level` folder judges only what the watcher decides by it: the
    /// names of the items directly in it and its own top level. Deeper targets and
    /// a recursive conversion of it are judged from the folders around it.
    #[test]
    fn a_top_level_root_judges_only_its_own_items() {
        let at = |pattern| {
            Some(Protection {
                pattern,
                inside: false,
            })
        };
        let inside = |pattern| {
            Some(Protection {
                pattern,
                inside: true,
            })
        };
        let p = Path::new;
        let lib = || [PathBuf::from("/h/Library")];
        for r in [
            rules(&["/h/Library"])
                .with_watch_roots([PathBuf::from("/h")])
                .with_top_level_roots(lib()),
            rules(&["/h/Library"]).with_top_level_roots(lib()),
        ] {
            assert_eq!(r.protecting(p("/h/Library/a"), TargetScope::Name), None);
            assert_eq!(r.protecting(p("/h/Library"), TargetScope::TopLevel), None);
            assert_eq!(
                r.protecting(p("/h/Library/a/b"), TargetScope::Name),
                inside("/h/Library")
            );
            assert_eq!(
                r.protecting(p("/h/Library"), TargetScope::Recursive),
                at("/h/Library")
            );
            assert_eq!(
                r.protecting(p("/h/Library/a"), TargetScope::TopLevel),
                inside("/h/Library")
            );
            assert_eq!(
                r.protecting(p("/h/Library/a"), TargetScope::Recursive),
                inside("/h/Library")
            );
            // Its own name belongs to the folder it lies in.
            assert_eq!(
                r.protecting(p("/h/Library"), TargetScope::Name),
                at("/h/Library")
            );
        }

        // A watched folder inside a `watch_top_level` one judges what lies in it.
        let r = rules(&["*.app"])
            .with_top_level_roots([PathBuf::from("/a.app")])
            .with_watch_roots([PathBuf::from("/a.app/b")]);
        assert_eq!(r.protecting(p("/a.app/b/x"), TargetScope::Name), None);
        assert_eq!(r.protecting(p("/a.app/b"), TargetScope::Recursive), None);
        assert_eq!(r.protecting(p("/a.app/b"), TargetScope::Name), None);
        assert_eq!(
            r.protecting(p("/a.app/c/x"), TargetScope::Name),
            inside("*.app")
        );
    }

    fn nfd(s: &str) -> String {
        s.nfd().collect()
    }

    // --- validation ---

    #[test]
    fn classifies_name_and_path() {
        assert_eq!(validate_pattern("*.app"), Ok(PatternKind::Name));
        assert_eq!(validate_pattern(".*"), Ok(PatternKind::Name));
        assert_eq!(validate_pattern("~foo"), Ok(PatternKind::Name));
        assert_eq!(validate_pattern("/Applications"), Ok(PatternKind::Path));
        assert_eq!(validate_pattern("~"), Ok(PatternKind::Path));
        assert_eq!(validate_pattern("~/Library/"), Ok(PatternKind::Path));
        assert_eq!(validate_pattern("  node_modules  "), Ok(PatternKind::Name));
    }

    #[test]
    fn rejects_invalid_patterns() {
        assert_eq!(validate_pattern("   "), Err(PatternError::Empty));
        assert_eq!(validate_pattern("foo/bar"), Err(PatternError::SlashInName));
        // A relative path keeps its error with a trailing slash too.
        assert_eq!(validate_pattern("foo/bar/"), Err(PatternError::SlashInName));
        assert_eq!(validate_pattern("a//b//"), Err(PatternError::SlashInName));
        assert_eq!(validate_pattern("/a/*"), Err(PatternError::WildcardInPath));
        assert_eq!(validate_pattern("~/a?"), Err(PatternError::WildcardInPath));
        assert_eq!(validate_pattern("."), Err(PatternError::DotName));
        assert_eq!(validate_pattern(".."), Err(PatternError::DotName));
        assert_eq!(validate_pattern("/"), Err(PatternError::RootPath));
        assert_eq!(validate_pattern("//"), Err(PatternError::RootPath));
    }

    /// A name pattern cannot end with `/` (it would read as "folders only"); a path
    /// pattern can, and names the same folder.
    #[test]
    fn rejects_a_name_pattern_ending_with_a_slash() {
        for raw in ["build/", "*/", " 자료*/ ", "a//", "~foo/"] {
            assert_eq!(
                validate_pattern(raw),
                Err(PatternError::TrailingSlashInName),
                "{raw:?}"
            );
        }
        let p = ProtectPattern::new("build/");
        assert_eq!(
            p.status,
            PatternStatus::Invalid(PatternError::TrailingSlashInName)
        );
        assert!(ProtectRules::new(&[p]).is_empty());
        assert_eq!(validate_pattern("~/"), Ok(PatternKind::Path));
        assert_eq!(validate_pattern("/Applications/"), Ok(PatternKind::Path));
    }

    #[test]
    fn pattern_leading_to_root_is_invalid() {
        let mut ps = vec![ProtectPattern::new("/Users/.."), ProtectPattern::new("/..")];
        refresh_pattern_statuses(&mut ps);
        for p in &ps {
            assert_eq!(p.status, PatternStatus::Invalid(PatternError::RootPath));
            assert_eq!(p.kind, Some(PatternKind::Path));
            assert_eq!(p.valid_kind(), None);
        }
        // Told apart by their text, like other invalid patterns.
        assert!(!ps[0].same_as(&ps[1]));
        assert!(ps[0].same_as(&ProtectPattern::new("/Users/..")));
        assert!(ProtectRules::new(&ps).is_empty());
    }

    #[test]
    fn invalid_pattern_is_preserved() {
        let p = ProtectPattern::new(" foo/bar ");
        assert_eq!(p.raw, "foo/bar");
        assert_eq!(p.kind, None);
        assert_eq!(p.status, PatternStatus::Invalid(PatternError::SlashInName));
    }

    // --- wildcard ---

    #[test]
    fn wildcard_matching() {
        let m = |p: &str, s: &str| {
            wildcard_match(
                &p.chars().collect::<Vec<_>>(),
                &s.chars().collect::<Vec<_>>(),
            )
        };
        assert!(m("*.app", "Foo.app"));
        assert!(m("*.app", ".app"));
        assert!(!m("*.app", "Foo.apps"));
        assert!(m(".*", ".git"));
        assert!(!m(".*", "git"));
        assert!(m("a?c", "abc"));
        assert!(!m("a?c", "ac"));
        assert!(m("*", ""));
        assert!(m("a*b*c", "aXXbYYc"));
        assert!(!m("a*b*c", "aXXbYY"));
        // A literal `*` in the name is an ordinary character.
        assert!(m("*.app", "*Foo.app"));
        assert!(m("*.app", "**.app"));
        assert!(m("a*b", "a*xb"));
        assert!(m("*", "*"));
        assert!(!m("a?c", "a*"));
    }

    #[test]
    fn name_with_literal_star_is_protected() {
        let r = rules(&["*.app"]);
        assert_eq!(
            r.check(Path::new("/w"), Path::new("/w/*Foo.app/Contents")),
            Some("*.app")
        );
    }

    // --- check ---

    #[test]
    fn name_pattern_matches_component_below_root() {
        let r = rules(&["*.app", ".*"]);
        let root = Path::new("/w");
        assert_eq!(r.check(root, Path::new("/w/Foo.app")), Some("*.app"));
        assert_eq!(
            r.check(root, Path::new("/w/Foo.app/Contents/x")),
            Some("*.app")
        );
        assert_eq!(r.check(root, Path::new("/w/a/.git/HEAD")), Some(".*"));
        assert_eq!(r.check(root, Path::new("/w/a/b.txt")), None);
    }

    #[test]
    fn components_above_root_are_ignored() {
        let r = rules(&[".*", "*.app"]);
        assert_eq!(
            r.check(Path::new("/w/.config"), Path::new("/w/.config/x")),
            None
        );
        assert_eq!(
            r.check(Path::new("/w/Foo.app"), Path::new("/w/Foo.app/y")),
            None
        );
    }

    #[test]
    fn nfd_name_matches_nfc_pattern_case_insensitively() {
        let r = rules(&["보관함.*"]);
        let path = PathBuf::from(format!("/w/{}", nfd("보관함.PhotosLibrary")));
        assert_eq!(r.check(Path::new("/w"), &path), Some("보관함.*"));
        let r = rules(&["*.APP"]);
        assert_eq!(
            r.check(Path::new("/w"), Path::new("/w/foo.app")),
            Some("*.APP")
        );
    }

    #[test]
    fn path_pattern_applies_only_strictly_inside_root() {
        let r = rules(&["/h/Library"]);
        // Root above the pattern: protected.
        assert_eq!(
            r.check(Path::new("/h"), Path::new("/h/Library")),
            Some("/h/Library")
        );
        assert_eq!(
            r.check(Path::new("/h"), Path::new("/h/Library/a/b")),
            Some("/h/Library")
        );
        assert_eq!(r.check(Path::new("/h"), Path::new("/h/Docs/a")), None);
        // Root equal to the pattern: not applied.
        assert_eq!(
            r.check(Path::new("/h/Library"), Path::new("/h/Library/a")),
            None
        );
        // Root inside the pattern (e.g. iCloud Drive inside ~/Library): not applied.
        assert_eq!(
            r.check(
                Path::new("/h/Library/Mobile Documents"),
                Path::new("/h/Library/Mobile Documents/x")
            ),
            None
        );
    }

    #[test]
    fn path_outside_root_is_not_checked() {
        let r = rules(&["*.app"]);
        assert_eq!(r.check(Path::new("/w"), Path::new("/other/Foo.app")), None);
    }

    #[test]
    fn empty_rules_protect_nothing() {
        let r = ProtectRules::empty();
        assert!(r.is_empty());
        assert_eq!(r.check(Path::new("/"), Path::new("/a/Foo.app")), None);
    }

    #[test]
    fn invalid_and_duplicate_patterns_are_not_compiled() {
        let mut ps = vec![
            ProtectPattern::new("*.app"),
            ProtectPattern::new("*.APP"),
            ProtectPattern::new("bad/name"),
        ];
        refresh_pattern_statuses(&mut ps);
        assert_eq!(ps[1].status, PatternStatus::Duplicate);
        let r = ProtectRules::new(&ps);
        assert_eq!(r.names.len(), 1);
        assert!(r.paths.is_empty());
    }

    // --- path keys ---

    #[test]
    fn missing_path_resolves_through_symlinked_ancestor() {
        let p = ProtectPattern::new("/tmp/nfd2nfc-test-does-not-exist/x");
        assert_eq!(p.status, PatternStatus::NotFound);
        let r = ProtectRules::new(&[p]);
        assert!(
            r.check(
                Path::new("/private/tmp"),
                Path::new("/private/tmp/nfd2nfc-test-does-not-exist/x/y")
            )
            .is_some()
        );
    }

    #[test]
    fn missing_path_resolves_dot_dot() {
        assert_eq!(
            resolve_path(Path::new("/nonexistent-nfd2nfc-xyz/a/../b")),
            (PathBuf::from("/nonexistent-nfd2nfc-xyz/b"), false)
        );
        assert_eq!(
            resolve_path(Path::new("/nonexistent-nfd2nfc-xyz/./a/..")),
            (PathBuf::from("/nonexistent-nfd2nfc-xyz"), false)
        );
        // Going back up into existing folders resolves them again.
        let tmp = fs::canonicalize("/tmp").unwrap();
        assert_eq!(
            resolve_path(Path::new("/nonexistent-nfd2nfc-xyz/../tmp/nfd2nfc-missing")),
            (tmp.join("nfd2nfc-missing"), false)
        );
        // The kernel does not resolve these (ENOENT), though the key is that of /tmp.
        assert_eq!(
            resolve_path(Path::new("/nonexistent-nfd2nfc-xyz/../tmp")),
            (tmp.clone(), false)
        );
        let (back, exists) = resolve_path(Path::new("/tmp/nonexistent-nfd2nfc-xyz/.."));
        assert_eq!(back.as_os_str(), tmp.as_os_str(), "no trailing slash");
        assert!(!exists);
        assert_eq!(resolve_path(Path::new("/tmp/../tmp")), (tmp, true));
    }

    #[test]
    fn missing_long_form_paths_use_the_short_form() {
        if Path::new("/System/Volumes/Data/private/tmp").exists() {
            assert_eq!(
                resolve_path(Path::new(
                    "/System/Volumes/Data/private/tmp/nonexistent-nfd2nfc-xyz/x"
                )),
                (
                    PathBuf::from("/private/tmp/nonexistent-nfd2nfc-xyz/x"),
                    false
                )
            );
        }
        // `..` goes up on the data volume: its `usr` is not the system `/usr`.
        if Path::new("/System/Volumes/Data/usr").exists() {
            assert_eq!(
                resolve_path(Path::new(
                    "/System/Volumes/Data/private/tmp/nonexistent-nfd2nfc-xyz/../../../usr/nonexistent-nfd2nfc"
                )),
                (
                    PathBuf::from("/System/Volumes/Data/usr/nonexistent-nfd2nfc"),
                    false
                )
            );
        }
    }

    #[test]
    fn tilde_expands_to_home() {
        let p = ProtectPattern::new("~");
        assert_eq!(p.kind, Some(PatternKind::Path));
        let home_key = path_key(&fs::canonicalize(&*HOME_DIR).unwrap());
        assert_eq!(p.key, home_key);
        // Extra slashes stay inside the home folder.
        assert_eq!(
            ProtectPattern::new("~//Library").key,
            ProtectPattern::new("~/Library").key
        );
    }

    // --- sorting and defaults ---

    #[test]
    fn sorts_paths_then_names_then_invalid() {
        let mut ps = vec![
            ProtectPattern::new("*.app"),
            ProtectPattern::new("bad/x"),
            ProtectPattern::new("/opt"),
            ProtectPattern::new(".*"),
            ProtectPattern::new("/Applications"),
            // Invalid once refreshed, but parsed as a path pattern.
            ProtectPattern::new("/Users/.."),
        ];
        sort_patterns(&mut ps);
        let raws: Vec<&str> = ps.iter().map(|p| p.raw.as_str()).collect();
        assert_eq!(
            raws,
            vec!["/Applications", "/opt", "/Users/..", "*.app", ".*", "bad/x"]
        );
    }

    #[test]
    fn defaults_are_valid_and_unique() {
        let ps = default_patterns();
        assert_eq!(ps.len(), DEFAULT_PROTECT_PATTERNS.len());
        for p in &ps {
            assert!(
                matches!(p.status, PatternStatus::Active | PatternStatus::NotFound),
                "{} has status {:?}",
                p.raw,
                p.status
            );
        }
    }
}
