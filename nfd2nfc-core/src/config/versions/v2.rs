//! Config format written by nfd2nfc 2.x (frozen).
//!
//! ```toml
//! [[paths]]
//! path = "~/Documents"
//! action = "watch"      # watch | ignore
//! mode = "recursive"    # recursive | children
//! ```

use super::v3;
use serde::Deserialize;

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

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Watch,
    Ignore,
}

#[derive(Deserialize)]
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
        let paths = self
            .paths
            .into_iter()
            .map(|e| v3::Entry {
                // 2.x read path text trimmed; version 3 takes it as written.
                path: e.path.trim().to_string(),
                action: match (e.action, e.mode) {
                    (Action::Watch, Mode::Recursive) => v3::Action::Watch,
                    (Action::Watch, Mode::Children) => v3::Action::WatchTopLevel,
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
