//! Opening watch folders before watching them. Opening a folder protected by macOS
//! privacy settings (Desktop, Documents, …) waits while macOS asks the user for access,
//! the first time for each build. The watcher opens new watch folders itself, off the
//! event loop where it can, and publishes in its heartbeat which one it is waiting for,
//! so the TUI and CLI do not take the waiting watcher for a stopped one. macOS keeps the
//! answer, so the event stream created next opens them without waiting.

use log::{info, warn};
use nfd2nfc_core::utils::{AccessWait, abbreviate_home_path};
use std::collections::HashSet;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::fsevents::Root;

/// How long a wait lasts before it is published: opening a folder normally takes no
/// time, so a wait shows only when something holds it up.
const SHOW_AFTER: Duration = Duration::from_secs(1);

struct Entry {
    id: u64,
    /// `None`: some watch folder, not known which.
    path: Option<PathBuf>,
    since: Instant,
    /// The event loop (or the startup before it) waits for this.
    on_loop: bool,
}

static WAITS: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn waits() -> std::sync::MutexGuard<'static, Vec<Entry>> {
    WAITS.lock().unwrap_or_else(|e| e.into_inner())
}

/// A wait in progress; it ends when dropped.
pub(super) struct Wait(u64);

impl Drop for Wait {
    fn drop(&mut self) {
        waits().retain(|e| e.id != self.0);
    }
}

/// Start a wait to open `path` (`None`: the watch folders). `on_loop`: the event loop
/// is blocked until it ends.
pub(super) fn begin(path: Option<&Path>, on_loop: bool) -> Wait {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    waits().push(Entry {
        id,
        path: path.map(Path::to_path_buf),
        since: Instant::now(),
        on_loop,
    });
    Wait(id)
}

/// Whether the event loop is blocked by a wait: it is then not stalled, only waiting.
/// Waits off the loop never count, so they cannot hide a loop that is really stuck.
pub(super) fn loop_waiting() -> bool {
    waits().iter().any(|e| e.on_loop)
}

/// The oldest wait that has lasted `SHOW_AFTER`.
fn shown(waits: &[Entry], now: Instant) -> Option<AccessWait> {
    waits
        .iter()
        .filter(|e| now.duration_since(e.since) >= SHOW_AFTER)
        .min_by_key(|e| e.since)
        .map(|e| match &e.path {
            Some(path) => AccessWait::Folder(path.clone()),
            None => AccessWait::WatchFolders,
        })
}

/// The heartbeat line for the wait to publish, or "" when there is none.
pub(super) fn heartbeat_suffix() -> String {
    shown(&waits(), Instant::now())
        .map(|w| w.to_line())
        .unwrap_or_default()
}

/// Folders a failure to open was reported for (once each per run).
static REPORTED: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

fn report_once(path: &Path) -> bool {
    REPORTED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashSet::new)
        .insert(path.to_path_buf())
}

/// Open each of `roots` that is not in `known` (already watched, so already opened),
/// waiting as long as that takes. Failures are logged; watching goes on as before.
pub(super) fn probe(roots: &[Root], known: &[Root], on_loop: bool) {
    for root in roots {
        if known.iter().any(|k| k.path == root.path) {
            continue;
        }
        let started = Instant::now();
        let result = {
            let _wait = begin(Some(&root.path), on_loop);
            open_dir(&root.path)
        };
        let shown_path = abbreviate_home_path(&root.path);
        let waited = started.elapsed();
        if waited >= SHOW_AFTER {
            info!("Waited {} s to open {}.", waited.as_secs(), shown_path);
        }
        let Err(e) = result else { continue };
        match e.raw_os_error() {
            Some(libc::ENOENT) | Some(libc::ENOTDIR) => {}
            Some(libc::EPERM) if report_once(&root.path) => warn!(
                "No access to {} ({}). Allow it in System Settings > Privacy & Security \
                 (Files and Folders or Full Disk Access), then restart the watcher.",
                shown_path, e
            ),
            Some(libc::EPERM) => {}
            _ if report_once(&root.path) => warn!("Cannot open {}: {}", shown_path, e),
            _ => {}
        }
    }
}

fn open_dir(path: &Path) -> std::io::Result<()> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    // SAFETY: `c_path` is a valid NUL-terminated string; the descriptor is closed below.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` was opened above and is not used after this.
    unsafe { libc::close(fd) };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: u64, path: Option<&str>, since: Instant) -> Entry {
        Entry {
            id,
            path: path.map(PathBuf::from),
            since,
            on_loop: false,
        }
    }

    #[test]
    fn the_oldest_wait_shows_once_it_lasted() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let waits = vec![
            entry(1, Some("/b"), ms(500)),
            entry(2, None, ms(200)),
            entry(3, Some("/a"), ms(0)),
        ];
        assert_eq!(shown(&waits, ms(999)), None);
        assert_eq!(
            shown(&waits, ms(1000)),
            Some(AccessWait::Folder("/a".into()))
        );
        assert_eq!(shown(&waits[..2], ms(1300)), Some(AccessWait::WatchFolders));
        assert_eq!(shown(&[], ms(5000)), None);
    }

    #[test]
    fn waits_end_when_dropped() {
        let path = PathBuf::from("/access-test-only");
        let mine = |w: &Vec<Entry>| w.iter().filter(|e| e.path.as_ref() == Some(&path)).count();
        let a = begin(Some(&path), false);
        let b = begin(Some(&path), false);
        assert_eq!(mine(&waits()), 2);
        drop(a);
        assert_eq!(mine(&waits()), 1);
        drop(b);
        assert_eq!(mine(&waits()), 0);
    }

    #[test]
    fn probing_opens_only_new_folders() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = |p: &Path| Root {
            path: p.to_path_buf(),
            recursive: true,
        };
        let missing = temp.path().join("missing");
        // A missing folder and a known one are fine; nothing waits afterwards.
        probe(
            &[root(temp.path()), root(&missing)],
            &[root(temp.path())],
            true,
        );
        assert!(open_dir(temp.path()).is_ok());
        assert_eq!(
            open_dir(&missing).unwrap_err().raw_os_error(),
            Some(libc::ENOENT)
        );
    }
}
