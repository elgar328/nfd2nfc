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
const PROCESS: &str = "pid";

/// A process, told apart from a later one that gets the same pid by its start time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessId {
    pub pid: i32,
    /// Start time in microseconds since the epoch, as the kernel keeps it (an `exec`
    /// keeps it).
    pub start_us: u64,
}

enum Lookup {
    Found(ProcessId),
    Gone,
    /// Not told: refused (another user's process, a sandboxed caller) or failed.
    Unknown,
}

fn lookup(pid: i32) -> Lookup {
    if pid <= 0 {
        return Lookup::Unknown;
    }
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: the buffer holds a `proc_bsdinfo` of `size` bytes.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if n == size {
        // SAFETY: zeroed, then filled in full by the kernel.
        let info = unsafe { info.assume_init() };
        if info.pbi_status == libc::SZOMB {
            return Lookup::Gone;
        }
        let start_us = info
            .pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(info.pbi_start_tvusec);
        return Lookup::Found(ProcessId { pid, start_us });
    }
    if n <= 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        Lookup::Gone
    } else {
        Lookup::Unknown
    }
}

impl ProcessId {
    /// This process, if the kernel tells its start time.
    pub fn current() -> Option<ProcessId> {
        match lookup(std::process::id() as i32) {
            Lookup::Found(p) => Some(p),
            _ => None,
        }
    }

    /// Whether this process still runs: `Some(false)` once it has ended (also when its
    /// pid now belongs to another process), `None` when the kernel does not tell.
    pub fn alive(&self) -> Option<bool> {
        match lookup(self.pid) {
            Lookup::Found(p) => Some(p == *self),
            Lookup::Gone => Some(false),
            Lookup::Unknown => None,
        }
    }

    fn to_line(self) -> String {
        format!("{PROCESS}\t{}\t{}\n", self.pid, self.start_us)
    }

    fn parse(line: &str) -> Option<ProcessId> {
        let (pid, start_us) = line
            .strip_prefix(PROCESS)?
            .strip_prefix('\t')?
            .split_once('\t')?;
        let pid = pid.parse().ok().filter(|&pid: &i32| pid > 0)?;
        Some(ProcessId {
            pid,
            start_us: start_us.parse().ok()?,
        })
    }
}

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
    /// The watcher process, telling whether it still runs (`None`: not published, as
    /// by older watchers).
    pub process: Option<ProcessId>,
    /// A watch folder it has been waiting to open for a while.
    pub waiting: Option<AccessWait>,
    /// It has no working event stream and retries: nothing is being watched. Not
    /// published while `waiting` is (one state line at a time).
    pub stream_down: bool,
}

impl HeartbeatInfo {
    /// The version and config hash lines, the process line, then the state line if
    /// any: the wait, else `stream-down`. The state line comes last, since a waiting
    /// path may hold newlines (older readers take the process line for the state line,
    /// so they show no state).
    pub fn to_text(&self) -> String {
        let process = self.process.map(ProcessId::to_line).unwrap_or_default();
        let state = match &self.waiting {
            Some(wait) => wait.to_line(),
            None if self.stream_down => format!("{STREAM_DOWN}\n"),
            None => String::new(),
        };
        format!("{}\n{}\n{process}{state}", self.version, self.config_hash)
    }

    /// Parse heartbeat text. Watchers before 3.0 wrote an empty file: `None`.
    pub fn parse(text: &str) -> Option<HeartbeatInfo> {
        let (version, rest) = text.split_once('\n')?;
        let (config_hash, rest) = rest.split_once('\n').unwrap_or((rest, ""));
        let (version, config_hash) = (version.trim(), config_hash.trim());
        let (process, rest) = match rest.split_once('\n') {
            Some((line, after)) => match ProcessId::parse(line) {
                Some(process) => (Some(process), after),
                None => (None, rest),
            },
            None => (None, rest),
        };
        (!version.is_empty() && !config_hash.is_empty()).then(|| HeartbeatInfo {
            version: version.to_string(),
            config_hash: config_hash.to_string(),
            process,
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
            process: None,
            waiting: None,
            stream_down: false,
        };
        assert_eq!(HeartbeatInfo::parse(&info.to_text()), Some(info.clone()));
        // With the process line, before the state line.
        info.process = Some(ProcessId {
            pid: 123,
            start_us: 1_765_000_000_123_456,
        });
        assert_eq!(
            info.to_text(),
            format!("3.0.0\n{}\npid\t123\t1765000000123456\n", info.config_hash)
        );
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
            format!(
                "3.0.0\n{}\npid\t123\t1765000000123456\nstream-down\n",
                info.config_hash
            )
        );
        assert_eq!(HeartbeatInfo::parse(&info.to_text()), Some(info.clone()));
        info.waiting = Some(AccessWait::WatchFolders);
        let parsed = HeartbeatInfo::parse(&info.to_text()).unwrap();
        assert_eq!(parsed.waiting, Some(AccessWait::WatchFolders));
        assert!(!parsed.stream_down);
        // Written by a watcher before the process line existed.
        let old = HeartbeatInfo::parse("3.0.0\nabc\nstream-down\n").unwrap();
        assert_eq!(old.process, None);
        assert!(old.stream_down);
        // A malformed process line is not one.
        for line in ["pid\t0\t1", "pid\t-1\t1", "pid\tx\t1", "pid\t1", "pid 1 2"] {
            let info = HeartbeatInfo::parse(&format!("3.0.0\nabc\n{line}\n")).unwrap();
            assert_eq!(info.process, None, "{line}");
        }
        assert_eq!(HeartbeatInfo::parse(""), None);
        assert_eq!(HeartbeatInfo::parse("3.0.0\n"), None);
        assert_ne!(config_hash("a"), config_hash("b"));
        assert_eq!(config_hash(""), "cbf29ce484222325");
    }

    #[test]
    fn a_process_is_alive_until_it_ends() {
        let me = ProcessId::current().expect("own process");
        assert_eq!(me.pid, std::process::id() as i32);
        assert_eq!(me.alive(), Some(true));
        // Another start time: a later process with the same pid.
        let later = ProcessId {
            start_us: me.start_us + 1,
            ..me
        };
        assert_eq!(later.alive(), Some(false));
        // A child that has ended and been waited for.
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("10")
            .spawn()
            .unwrap();
        let running = match lookup(child.id() as i32) {
            Lookup::Found(p) => p,
            _ => panic!("child not found"),
        };
        assert_eq!(running.alive(), Some(true));
        // Ended but not yet waited for: a zombie, which still holds its pid.
        child.kill().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while running.alive() != Some(false) {
            assert!(
                std::time::Instant::now() < deadline,
                "zombie still seen as alive"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(matches!(lookup(running.pid), Lookup::Gone));
        child.wait().unwrap();
        assert_eq!(running.alive(), Some(false));
    }
}
