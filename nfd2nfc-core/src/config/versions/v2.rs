//! Config format written by nfd2nfc 2.x (frozen).
//!
//! ```toml
//! [[paths]]
//! path = "~/Documents"
//! action = "watch"      # watch | ignore
//! mode = "recursive"    # recursive | children
//! ```

use super::v3;
use crate::utils::{expand_tilde, prefer_firmlink_path};
use serde::Deserialize;
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::config) struct File {
    #[serde(default)]
    paths: Vec<Entry>,
}

/// Unknown keys are allowed here because the 2.x parser allowed them.
#[derive(Deserialize)]
struct Entry {
    path: String,
    action: Action,
    mode: Mode,
}

#[derive(Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Watch,
    Ignore,
}

#[derive(Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Recursive,
    Children,
}

impl File {
    pub(in crate::config) fn parse(content: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(content)
    }

    /// 2.x had no protect patterns, so the upgraded file gets the defaults. Reads the
    /// file system to drop entries 2.x did not apply (see [`applied_entries`]).
    pub(in crate::config) fn upgrade(self) -> v3::File {
        let paths = applied_entries(self.paths)
            .into_iter()
            .map(|e| v3::Entry {
                // 2.x read path text trimmed; version 3 takes it as written.
                path: e.path.trim().to_string(),
                action: match (e.action, e.mode) {
                    (Action::Watch, Mode::Recursive) => v3::Action::Watch,
                    (Action::Watch, Mode::Children) => v3::Action::WatchTopLevel,
                    // 2.x applied ignore + children to the direct children only.
                    // Version 3 has no such rule, so it becomes a full exclude
                    // (converts less, never more). The 2.x TUI always saved ignore
                    // entries as recursive, so only hand-edited files have this.
                    (Action::Ignore, _) => v3::Action::Exclude,
                },
            })
            .collect();
        v3::File {
            config_version: None,
            protect_patterns: None,
            paths,
        }
    }
}

/// Keep, of the entries for the same folder, only the one 2.x applied; the others
/// had no effect in 2.x (the original file is kept as the migration backup).
///
/// 2.x (`compute_statuses`, phase 1) grouped entries by canonical path, took the
/// action of the first entry in a group, and among the entries with that action
/// applied the recursive one, then the earlier one. Version 3 sorts entries by their
/// text, so two spellings of one folder (a symlink, say) cannot be ordered to keep
/// that choice; dropping the losers keeps it.
///
/// This reads the file system: 2.x decided by canonical paths, so they are needed
/// to group entries as 2.x did. A path that does not resolve (or is relative) is
/// grouped by its text, `~` expanded, as 2.x would once it exists.
fn applied_entries(entries: Vec<Entry>) -> Vec<Entry> {
    let keys: Vec<PathBuf> = entries.iter().map(|e| folder_key(&e.path)).collect();
    let mut keep = vec![false; entries.len()];
    let mut seen = HashSet::new();
    for (i, key) in keys.iter().enumerate() {
        if !seen.insert(key) {
            continue;
        }
        let action = entries[i].action;
        let winner = (i..entries.len())
            .filter(|&j| keys[j] == *key && entries[j].action == action)
            .min_by_key(|&j| (entries[j].mode != Mode::Recursive, j))
            .unwrap_or(i);
        keep[winner] = true;
    }
    entries
        .into_iter()
        .zip(keep)
        .filter_map(|(e, keep)| keep.then_some(e))
        .collect()
}

/// What 2.x compared to tell whether two entries name the same folder.
fn folder_key(path: &str) -> PathBuf {
    let expanded = expand_tilde(path.trim());
    if !expanded.is_absolute() {
        return expanded;
    }
    fs::canonicalize(&expanded)
        .map(prefer_firmlink_path)
        .unwrap_or(expanded)
}
