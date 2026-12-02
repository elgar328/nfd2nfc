//! Config format written by nfd2nfc 2.x (frozen).
//!
//! ```toml
//! [[paths]]
//! path = "~/Documents"
//! action = "watch"      # watch | ignore
//! mode = "recursive"    # recursive | children
//! ```

use super::v3;
use crate::utils::expand_tilde;
use serde::Deserialize;
use std::collections::HashSet;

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

    /// 2.x had no protect patterns, so the upgraded file gets the defaults.
    pub(in crate::config) fn upgrade(self) -> v3::File {
        let paths = winner_first(self.paths)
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

/// Put the entry 2.x applied first among the entries for the same path, since
/// version 3 applies the first one and marks the others Duplicate.
///
/// 2.x (`compute_statuses`, phase 1) took the action of the first entry for a path,
/// and among the entries with that action preferred recursive over children, then
/// the earlier one. Paths are compared as text (`~` expanded, trimmed as 2.x read
/// them), not resolved: aliases through symlinks keep version 3's order.
fn winner_first(mut entries: Vec<Entry>) -> Vec<Entry> {
    let key = |e: &Entry| expand_tilde(e.path.trim());
    let mut seen = HashSet::new();
    for i in 0..entries.len() {
        let k = key(&entries[i]);
        if !seen.insert(k.clone()) {
            continue;
        }
        let action = entries[i].action;
        let winner = (i..entries.len())
            .filter(|&j| entries[j].action == action && key(&entries[j]) == k)
            .min_by_key(|&j| (entries[j].mode != Mode::Recursive, j))
            .unwrap_or(i);
        // The winner moves to `i`; the entries in between keep their order.
        entries[i..=winner].rotate_right(1);
    }
    entries
}
