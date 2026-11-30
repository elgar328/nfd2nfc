use crate::constants::HOME_DIR;
use std::path::{Path, PathBuf};

pub fn expand_tilde(path: &str) -> PathBuf {
    if let Some(stripped) = path.strip_prefix("~/") {
        HOME_DIR.join(stripped)
    } else {
        PathBuf::from(path)
    }
}

pub fn abbreviate_home_path(path: &Path) -> String {
    if let Ok(rest) = path.strip_prefix(&*HOME_DIR) {
        format!("~/{}", rest.display())
    } else {
        path.display().to_string()
    }
}

/// Hash recorded for a missing config file.
pub const CONFIG_HASH_NONE: &str = "none";
/// Hash recorded while the watcher runs without a valid config.
pub const CONFIG_HASH_INVALID: &str = "-";

/// Stable hash (FNV-1a, 64-bit) of config file text. The watcher publishes the hash
/// of the config it applied; the TUI and CLI compare it with the file.
pub fn config_hash(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Hash of the config file as it is now on disk.
pub fn current_config_hash(path: &Path) -> String {
    match std::fs::read_to_string(path) {
        Ok(text) => config_hash(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => CONFIG_HASH_NONE.to_string(),
        Err(_) => CONFIG_HASH_INVALID.to_string(),
    }
}

/// What a running watcher writes into its heartbeat file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeartbeatInfo {
    pub version: String,
    /// Hash of the applied config text, `CONFIG_HASH_NONE` or `CONFIG_HASH_INVALID`.
    pub config_hash: String,
}

impl HeartbeatInfo {
    pub fn to_text(&self) -> String {
        format!("{}\n{}\n", self.version, self.config_hash)
    }

    /// Parse heartbeat text. Watchers before 3.0 wrote an empty file: `None`.
    pub fn parse(text: &str) -> Option<HeartbeatInfo> {
        let mut lines = text.lines();
        let version = lines.next()?.trim();
        let config_hash = lines.next()?.trim();
        (!version.is_empty() && !config_hash.is_empty()).then(|| HeartbeatInfo {
            version: version.to_string(),
            config_hash: config_hash.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_round_trip() {
        let info = HeartbeatInfo {
            version: "3.0.0".into(),
            config_hash: config_hash("config_version = 3\n"),
        };
        assert_eq!(HeartbeatInfo::parse(&info.to_text()), Some(info));
        assert_eq!(HeartbeatInfo::parse(""), None);
        assert_ne!(config_hash("a"), config_hash("b"));
        assert_eq!(config_hash(""), "cbf29ce484222325");
    }
}
