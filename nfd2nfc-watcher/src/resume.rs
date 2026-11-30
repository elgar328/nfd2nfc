//! Resume from the FSEvents change history instead of scanning at startup.
//!
//! On a clean stop the watcher saves the id of the last event it fully handled.
//! The next start replays the history after that id instead of walking every
//! watched folder. This is only an optimization: whenever anything is uncertain,
//! the watcher does the full startup scan as before.
//!
//! - Saved only when the stop was clean, everything was handled, and nothing went
//!   wrong during the run (see `watcher.rs`).
//! - Used only when the build, the config text, the applied rules and the volume
//!   are all unchanged, the last full scan is recent, and every watched folder is on
//!   the internal data volume (changes made to other volumes on other computers are
//!   not in this Mac's history).
//! - The file is deleted as soon as it is read, so a crash means a full scan next.

use crate::fsevents;
use nfd2nfc_core::constants::HEARTBEAT_PATH;
use nfd2nfc_core::utils::{CONFIG_HASH_INVALID, CONFIG_HASH_NONE};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

/// A full startup scan is done at least this often, whatever the history says.
pub const MAX_FULL_SCAN_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
/// Give up on the history if it has not finished replaying by then.
pub const HISTORY_TIMEOUT: Duration = Duration::from_secs(10);
/// Give up on the history after this many replayed events (about 5 s of replay).
pub const HISTORY_MAX_EVENTS: u64 = 300_000;
/// How long a stop may wait for pending work before giving up on saving.
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(3);

/// Volume holding the user's data on macOS 10.15 and later.
const DATA_VOLUME: &str = "/System/Volumes/Data";

/// This build of the watcher: the version, and the size and modification time of
/// the executable (a development build keeps its version across rebuilds, and a
/// rebuilt watcher may convert differently). Taken once when the process starts, so
/// a stopping old process never records the id of a binary rebuilt meanwhile.
static BUILD_ID: OnceLock<Option<String>> = OnceLock::new();

/// Determine the build id. Call when the process starts.
pub fn init_build_id() {
    BUILD_ID.get_or_init(|| {
        let exe = std::env::current_exe().ok()?;
        let meta = std::fs::metadata(exe).ok()?;
        Some(format!(
            "{}+{}.{:09}.{}",
            env!("CARGO_PKG_VERSION"),
            meta.mtime(),
            meta.mtime_nsec(),
            meta.len()
        ))
    });
}

/// The build id, or `None` if it could not be determined (then no state is saved
/// or used).
pub fn build_id() -> Option<&'static str> {
    BUILD_ID.get().and_then(|id| id.as_deref())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeState {
    /// Build id of the watcher that saved it (see `BUILD_ID`).
    pub version: String,
    pub config_hash: String,
    pub rules_fingerprint: String,
    /// FSEvents database id of the data volume.
    pub uuid: String,
    /// Every change up to this event id was handled.
    pub event_id: u64,
    /// When the last full startup scan was requested (unix seconds).
    pub last_full_scan: u64,
}

const KEYS: [&str; 6] = [
    "version",
    "config_hash",
    "rules_fingerprint",
    "uuid",
    "event_id",
    "last_full_scan",
];

impl ResumeState {
    pub fn to_text(&self) -> String {
        format!(
            "version={}\nconfig_hash={}\nrules_fingerprint={}\nuuid={}\nevent_id={}\nlast_full_scan={}\n",
            self.version,
            self.config_hash,
            self.rules_fingerprint,
            self.uuid,
            self.event_id,
            self.last_full_scan
        )
    }

    /// Parse the saved text. Anything unexpected (missing, unknown or repeated keys,
    /// bad numbers) gives `None`.
    pub fn parse(text: &str) -> Option<ResumeState> {
        let mut values: [Option<&str>; 6] = [None; 6];
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            let (key, value) = line.split_once('=')?;
            let i = KEYS.iter().position(|k| *k == key)?;
            if values[i].replace(value).is_some() {
                return None;
            }
        }
        let [
            version,
            config_hash,
            fingerprint,
            uuid,
            event_id,
            last_full_scan,
        ] = values;
        Some(ResumeState {
            version: version?.to_string(),
            config_hash: config_hash?.to_string(),
            rules_fingerprint: fingerprint?.to_string(),
            uuid: uuid?.to_string(),
            event_id: event_id?.parse().ok()?,
            last_full_scan: last_full_scan?.parse().ok()?,
        })
    }
}

fn state_path() -> PathBuf {
    HEARTBEAT_PATH.with_file_name("resume-state")
}

/// Read the saved state and delete it, so it is used at most once. If it cannot be
/// deleted it is not used either.
pub fn take() -> Option<ResumeState> {
    let path = state_path();
    let text = std::fs::read_to_string(&path).ok()?;
    std::fs::remove_file(&path).ok()?;
    // Make the removal durable, so a crash cannot bring the state back for a second
    // use (best effort).
    if let Some(dir) = path.parent()
        && let Ok(d) = std::fs::File::open(dir)
    {
        let _ = d.sync_all();
    }
    ResumeState::parse(&text)
}

pub fn save(state: &ResumeState) -> std::io::Result<()> {
    let path = state_path();
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, state.to_text())?;
    std::fs::rename(&tmp, &path)
}

pub fn discard() {
    let _ = std::fs::remove_file(state_path());
}

/// Device number and FSEvents database id of the data volume.
pub fn data_volume() -> Option<(u64, String)> {
    let dev = std::fs::metadata(DATA_VOLUME).ok()?.dev() as u64;
    let uuid = fsevents::volume_uuid(dev)?;
    Some((dev, uuid))
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// What the watcher sees at startup, to compare with the saved state.
pub struct Now<'a> {
    /// Build id of this process (see `BUILD_ID`).
    pub version: Option<&'a str>,
    pub config_hash: &'a str,
    pub fingerprint: &'a str,
    pub unix_time: u64,
    pub current_event_id: u64,
    pub data_volume: Option<(u64, String)>,
    /// Devices of the watch and top-level entries.
    pub entry_devs: Vec<u64>,
}

/// Decide whether the history can replace the startup scan. Returns the event id to
/// replay from, or why not.
pub fn plan_resume(state: Option<&ResumeState>, now: &Now) -> Result<u64, &'static str> {
    let s = state.ok_or("no state saved by a clean stop")?;
    let build = now
        .version
        .ok_or("the watcher build cannot be identified")?;
    if s.version != build {
        return Err("the watcher build changed");
    }
    if now.config_hash == CONFIG_HASH_INVALID || now.config_hash == CONFIG_HASH_NONE {
        return Err("there is no valid config");
    }
    if s.config_hash != now.config_hash {
        return Err("the config changed");
    }
    if s.rules_fingerprint != now.fingerprint {
        return Err("watched folders changed on disk");
    }
    if s.last_full_scan > now.unix_time {
        return Err("the clock moved backwards");
    }
    if now.unix_time - s.last_full_scan > MAX_FULL_SCAN_AGE.as_secs() {
        return Err("the last full scan is more than 7 days old");
    }
    if s.event_id == 0 || s.event_id == u64::MAX || s.event_id > now.current_event_id {
        return Err("the saved event id is out of range");
    }
    let (dev, uuid) = now
        .data_volume
        .as_ref()
        .ok_or("the data volume keeps no change history")?;
    if now.entry_devs.is_empty() {
        return Err("no folders are watched");
    }
    if now.entry_devs.iter().any(|d| d != dev) {
        return Err("a watched folder is not on the data volume");
    }
    if s.uuid != *uuid {
        return Err("the change history was reset");
    }
    Ok(s.event_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> ResumeState {
        ResumeState {
            version: "3.0.0".into(),
            config_hash: "abc".into(),
            rules_fingerprint: "fp".into(),
            uuid: "U".into(),
            event_id: 100,
            last_full_scan: 1_000_000,
        }
    }

    fn now() -> Now<'static> {
        Now {
            version: Some("3.0.0"),
            config_hash: "abc",
            fingerprint: "fp",
            unix_time: 1_000_100,
            current_event_id: 200,
            data_volume: Some((7, "U".into())),
            entry_devs: vec![7, 7],
        }
    }

    #[test]
    fn text_round_trip_and_bad_input() {
        let s = state();
        assert_eq!(ResumeState::parse(&s.to_text()), Some(s.clone()));
        assert_eq!(ResumeState::parse(""), None);
        assert_eq!(ResumeState::parse("version=3.0.0\n"), None);
        let extra = format!("{}other=1\n", s.to_text());
        assert_eq!(ResumeState::parse(&extra), None);
        let repeated = format!("{}event_id=5\n", s.to_text());
        assert_eq!(ResumeState::parse(&repeated), None);
        let bad = s.to_text().replace("event_id=100", "event_id=x");
        assert_eq!(ResumeState::parse(&bad), None);
    }

    #[test]
    fn resumes_only_when_everything_matches() {
        let s = state();
        assert_eq!(plan_resume(Some(&s), &now()), Ok(100));
        assert!(plan_resume(None, &now()).is_err());

        let fails = |f: &dyn Fn(&mut ResumeState, &mut Now)| {
            let mut s = state();
            let mut n = now();
            f(&mut s, &mut n);
            plan_resume(Some(&s), &n).is_err()
        };
        assert!(fails(&|s, _| s.version = "2.9".into()));
        assert!(fails(&|s, _| s.version = "3.0.0+1.000000002.3".into()));
        assert!(fails(&|_, n| n.version = None));
        assert!(fails(&|_, n| n.config_hash = CONFIG_HASH_INVALID));
        assert!(fails(&|_, n| n.config_hash = CONFIG_HASH_NONE));
        assert!(fails(&|s, _| s.config_hash = "other".into()));
        assert!(fails(&|s, _| s.rules_fingerprint = "other".into()));
        assert!(fails(&|s, _| s.last_full_scan = 2_000_000));
        assert!(fails(&|_, n| n.unix_time = 1_000_000 + 8 * 24 * 3600));
        assert!(fails(&|s, _| s.event_id = 0));
        assert!(fails(&|s, _| s.event_id = u64::MAX));
        assert!(fails(&|s, _| s.event_id = 201));
        assert!(fails(&|_, n| n.data_volume = None));
        assert!(fails(&|_, n| n.entry_devs.clear()));
        assert!(fails(&|_, n| n.entry_devs.push(8)));
        assert!(fails(&|s, _| s.uuid = "V".into()));
    }
}
