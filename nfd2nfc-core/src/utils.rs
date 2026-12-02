use crate::constants::HOME_DIR;
use std::path::{Path, PathBuf};

pub fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        HOME_DIR.clone()
    } else if let Some(stripped) = path.strip_prefix("~/") {
        // Extra slashes after `~` do not make the rest absolute ("~//a" is "~/a").
        HOME_DIR.join(stripped.trim_start_matches('/'))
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
        if rest.as_os_str().is_empty() {
            return "~".to_string();
        }
        format!("~/{}", rest.display())
    } else {
        path.display().to_string()
    }
}

/// `n` followed by `noun`, made plural with an `s` unless `n` is 1 ("1 error",
/// "2 errors").
pub fn count(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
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

/// A watch folder the watcher is waiting to open, as published in its heartbeat. Opening
/// a folder protected by macOS privacy settings (Desktop, Documents, …) waits while macOS
/// asks the user for access; a slow volume looks the same.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessWait {
    Folder(PathBuf),
    /// A watch folder, not known which one: the event stream opens the folders itself.
    WatchFolders,
}

const WAITING_TO_OPEN: &str = "waiting-to-open";
const STREAM_DOWN: &str = "stream-down";

impl AccessWait {
    /// The heartbeat line for this wait, ending in a newline.
    pub fn to_line(&self) -> String {
        match self {
            AccessWait::Folder(path) => format!("{WAITING_TO_OPEN}\t{}\n", path.display()),
            AccessWait::WatchFolders => format!("{WAITING_TO_OPEN}\n"),
        }
    }

    fn parse(rest: &str) -> Option<AccessWait> {
        let rest = rest.strip_suffix('\n').unwrap_or(rest);
        if rest == WAITING_TO_OPEN {
            return Some(AccessWait::WatchFolders);
        }
        let path = rest.strip_prefix(WAITING_TO_OPEN)?.strip_prefix('\t')?;
        (!path.is_empty()).then(|| AccessWait::Folder(PathBuf::from(path)))
    }
}

/// What a running watcher writes into its heartbeat file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeartbeatInfo {
    pub version: String,
    /// Hash of the applied config text, `CONFIG_HASH_NONE` or `CONFIG_HASH_INVALID`.
    pub config_hash: String,
    /// A watch folder it has been waiting to open for a while.
    pub waiting: Option<AccessWait>,
    /// It has no working event stream and retries: nothing is being watched. Not
    /// published while `waiting` is (one state line at a time).
    pub stream_down: bool,
}

impl HeartbeatInfo {
    /// Two lines, then the state line if any: the wait, else `stream-down` (readers
    /// before it read two lines only).
    pub fn to_text(&self) -> String {
        let state = match &self.waiting {
            Some(wait) => wait.to_line(),
            None if self.stream_down => format!("{STREAM_DOWN}\n"),
            None => String::new(),
        };
        format!("{}\n{}\n{}", self.version, self.config_hash, state)
    }

    /// Parse heartbeat text. Watchers before 3.0 wrote an empty file: `None`.
    pub fn parse(text: &str) -> Option<HeartbeatInfo> {
        let (version, rest) = text.split_once('\n')?;
        let (config_hash, rest) = rest.split_once('\n').unwrap_or((rest, ""));
        let (version, config_hash) = (version.trim(), config_hash.trim());
        (!version.is_empty() && !config_hash.is_empty()).then(|| HeartbeatInfo {
            version: version.to_string(),
            config_hash: config_hash.to_string(),
            // The rest of the text without its final newline is the state line; a path
            // in it may hold any character, newlines included.
            waiting: AccessWait::parse(rest),
            stream_down: rest.strip_suffix('\n').unwrap_or(rest) == STREAM_DOWN,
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
/// unescaped and otherwise taken exactly as written (launchd does the same). The plist
/// is the one the TUI writes (escaped with `xml_escape`), so this is not a general
/// plist parser.
pub fn plist_program_path(content: &str) -> Option<String> {
    let key = "ProgramArguments";
    let after_key = &content[content.find(key)? + key.len()..];
    let value_start = after_key.find("<string>")? + "<string>".len();
    let value_end = value_start + after_key[value_start..].find("</string>")?;
    let value = &after_key[value_start..value_end];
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
                     <string>/opt/homebrew/opt/nfd2nfc/bin/nfd2nfc-watcher</string>\n\
                     <string>--flag</string>\n</array>\n</dict>";
        assert_eq!(
            plist_program_path(plist).as_deref(),
            Some("/opt/homebrew/opt/nfd2nfc/bin/nfd2nfc-watcher")
        );
        assert_eq!(plist_program_path("<key>Label</key>"), None);
        // Spaces belong to the path, as launchd reads it.
        let path = " /Users/a/b /nfd2nfc-watcher ";
        let plist = format!(
            "<key>ProgramArguments</key>\n<array>\n<string>{}</string>\n</array>",
            xml_escape(path)
        );
        assert_eq!(plist_program_path(&plist).as_deref(), Some(path));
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
    fn counts_with_plural() {
        assert_eq!(count(0, "error"), "0 errors");
        assert_eq!(count(1, "error"), "1 error");
        assert_eq!(count(2, "protected item"), "2 protected items");
    }

    #[test]
    fn home_is_written_as_tilde() {
        assert_eq!(expand_tilde("~"), *HOME_DIR);
        assert_eq!(expand_tilde("~/a"), HOME_DIR.join("a"));
        assert_eq!(expand_tilde("~a"), PathBuf::from("~a"));
        assert_eq!(expand_tilde("~//a"), HOME_DIR.join("a"));
        assert_eq!(expand_tilde("~///a/b"), HOME_DIR.join("a/b"));
        assert!(expand_tilde("~//").starts_with(&*HOME_DIR));
        assert_eq!(abbreviate_home_path(&HOME_DIR), "~");
        assert_eq!(abbreviate_home_path(&HOME_DIR.join("a")), "~/a");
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
        let mut info = HeartbeatInfo {
            version: "3.0.0".into(),
            config_hash: config_hash("config_version = 3\n"),
            waiting: None,
            stream_down: false,
        };
        assert_eq!(HeartbeatInfo::parse(&info.to_text()), Some(info.clone()));
        // Written by a watcher before the wait line existed, also without the last newline.
        assert_eq!(
            HeartbeatInfo::parse("3.0.0\nabc\n").map(|i| i.waiting),
            Some(None)
        );
        assert_eq!(
            HeartbeatInfo::parse("3.0.0\nabc").map(|i| i.config_hash),
            Some("abc".to_string())
        );
        for waiting in [
            AccessWait::WatchFolders,
            AccessWait::Folder("/Users/a/Desk top/\t\nx".into()),
            AccessWait::Folder("/a\n".into()),
        ] {
            info.waiting = Some(waiting);
            assert_eq!(HeartbeatInfo::parse(&info.to_text()), Some(info.clone()));
        }
        // Stream down, published only while nothing is being waited for.
        info.waiting = None;
        info.stream_down = true;
        assert_eq!(
            info.to_text(),
            format!("3.0.0\n{}\nstream-down\n", info.config_hash)
        );
        assert_eq!(HeartbeatInfo::parse(&info.to_text()), Some(info.clone()));
        info.waiting = Some(AccessWait::WatchFolders);
        let parsed = HeartbeatInfo::parse(&info.to_text()).unwrap();
        assert_eq!(parsed.waiting, Some(AccessWait::WatchFolders));
        assert!(!parsed.stream_down);
        assert_eq!(HeartbeatInfo::parse(""), None);
        assert_eq!(HeartbeatInfo::parse("3.0.0\n"), None);
        assert_ne!(config_hash("a"), config_hash("b"));
        assert_eq!(config_hash(""), "cbf29ce484222325");
    }
}
