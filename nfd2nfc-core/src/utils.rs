use crate::constants::HOME_DIR;
use std::path::{Path, PathBuf};

pub fn expand_tilde(path: &str) -> PathBuf {
    if let Some(stripped) = path.strip_prefix("~/") {
        HOME_DIR.join(stripped)
    } else {
        PathBuf::from(path)
    }
}

/// The same item without the `/System/Volumes/Data` prefix, if that path leads to it
/// (firmlinks such as `/Users`). File system events report the short form.
pub fn prefer_firmlink_path(path: PathBuf) -> PathBuf {
    use std::os::unix::fs::MetadataExt;
    let Ok(rest) = path.strip_prefix("/System/Volumes/Data") else {
        return path;
    };
    if rest.as_os_str().is_empty() {
        return path;
    }
    let short = Path::new("/").join(rest);
    let same = match (
        std::fs::symlink_metadata(&path),
        std::fs::symlink_metadata(&short),
    ) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    };
    if same { short } else { path }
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

/// Escape text for an XML element, such as a path in a plist `<string>`.
pub fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The program a launchd plist runs: the first `<string>` after `ProgramArguments`,
/// unescaped. The plist is the one the TUI writes (escaped with `xml_escape`), so
/// this is not a general plist parser.
pub fn plist_program_path(content: &str) -> Option<String> {
    let key = "ProgramArguments";
    let after_key = &content[content.find(key)? + key.len()..];
    let value_start = after_key.find("<string>")? + "<string>".len();
    let value_end = value_start + after_key[value_start..].find("</string>")?;
    let value = after_key[value_start..value_end].trim();
    // `&amp;` last, so an escaped `&lt;` (`&amp;lt;`) stays `&lt;`.
    Some(
        value
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_program_path_is_the_first_argument() {
        let plist = "<dict>\n<key>Label</key>\n<string>x</string>\n\
                     <key>ProgramArguments</key>\n<array>\n\
                     <string> /opt/homebrew/opt/nfd2nfc/bin/nfd2nfc-watcher </string>\n\
                     <string>--flag</string>\n</array>\n</dict>";
        assert_eq!(
            plist_program_path(plist).as_deref(),
            Some("/opt/homebrew/opt/nfd2nfc/bin/nfd2nfc-watcher")
        );
        assert_eq!(plist_program_path("<key>Label</key>"), None);
        // Paths are escaped when written and unescaped when read.
        let path = "/Users/a/R&D <x>/&lt;/nfd2nfc-watcher";
        let plist = format!(
            "<key>ProgramArguments</key>\n<array>\n<string>{}</string>\n</array>",
            xml_escape(path)
        );
        assert!(!plist.contains("R&D"));
        assert_eq!(plist_program_path(&plist).as_deref(), Some(path));
        assert_eq!(
            plist_program_path("<key>ProgramArguments</key><string>"),
            None
        );
    }

    #[test]
    fn firmlinked_paths_use_the_short_form() {
        let data = PathBuf::from("/System/Volumes/Data/private/tmp");
        if data.exists() {
            assert_eq!(prefer_firmlink_path(data), PathBuf::from("/private/tmp"));
        }
        // `/usr` on the data volume is not the system `/usr`.
        let usr = PathBuf::from("/System/Volumes/Data/usr");
        assert_eq!(prefer_firmlink_path(usr.clone()), usr);
        let missing = PathBuf::from("/System/Volumes/Data/nonexistent-nfd2nfc");
        assert_eq!(prefer_firmlink_path(missing.clone()), missing);
        assert_eq!(
            prefer_firmlink_path(PathBuf::from("/Users")),
            PathBuf::from("/Users")
        );
    }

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
