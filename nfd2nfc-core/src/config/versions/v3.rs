//! Config format of nfd2nfc 3.x (current).
//!
//! ```toml
//! config_version = 3
//! protect_patterns = ["~/Library", ".*"]   # missing = defaults, [] = none
//!
//! [[paths]]
//! path = "~/Documents"
//! action = "watch"      # watch | watch_top_level | exclude
//! ```
//!
//! Files written by 3.0 development builds have no `config_version`.

use serde::Deserialize;

#[derive(Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::config) struct File {
    /// Validated by `detect_version` before this type is parsed.
    pub config_version: Option<u32>,
    pub protect_patterns: Option<Vec<String>>,
    #[serde(default)]
    pub paths: Vec<Entry>,
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::config) struct Entry {
    pub path: String,
    pub action: Action,
}

/// Actions as spelled in a version 3 file. Kept separate from the public
/// `PathAction` so that changing the model never changes how this format reads.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::config) enum Action {
    Watch,
    WatchTopLevel,
    Exclude,
}

impl File {
    pub(in crate::config) fn parse(content: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(content)
    }

    #[cfg(test)]
    pub(in crate::config) fn without_version(self) -> Self {
        Self {
            config_version: None,
            ..self
        }
    }
}
