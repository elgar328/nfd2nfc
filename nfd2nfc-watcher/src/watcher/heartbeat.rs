//! The heartbeat file (liveness and applied config for the TUI/CLI) and config file
//! polling.

use super::access;
use super::events::off_workers;
use log::{info, warn};
use nfd2nfc_core::constants::{CONFIG_PATH, HEARTBEAT_INTERVAL, HEARTBEAT_PATH};
use nfd2nfc_core::file_stamp::FileStamp;
use nfd2nfc_core::utils::{AccessWait, HeartbeatInfo, ProcessId};
use std::ffi::CString;
use std::fs::Metadata;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::spawn;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

/// Write the heartbeat file without readers ever seeing it empty.
pub(crate) fn write_heartbeat(text: &str) -> io::Result<()> {
    write_file(&HEARTBEAT_PATH, text).map(drop)
}

/// The heartbeat file as this process last left it.
struct Written {
    text: String,
    dev: u64,
    ino: u64,
    len: u64,
    /// (seconds, nanoseconds), as lstat reads it back.
    mtime: (i64, i64),
    /// The last full rewrite.
    rewritten_at: Instant,
}

/// Longest time between two full rewrites of the heartbeat file. In between, a
/// heartbeat whose text did not change only gets a new mtime (no data written).
const FULL_REWRITE: Duration = Duration::from_secs(60);

/// Write `text` to `path` (a temporary file renamed over it, so readers never see it
/// empty) and record the file it left.
fn write_file(path: &Path, text: &str) -> io::Result<Written> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)?;
    let meta = std::fs::symlink_metadata(path)?;
    Ok(Written {
        text: text.to_string(),
        dev: meta.dev(),
        ino: meta.ino(),
        len: meta.len(),
        mtime: mtime_of(&meta),
        rewritten_at: Instant::now(),
    })
}

fn mtime_of(meta: &Metadata) -> (i64, i64) {
    (meta.mtime(), meta.mtime_nsec())
}

/// Refresh the heartbeat file at `path` with `text`. While it is still the file `last`
/// describes (same text, same file, not changed by anyone since) and its last full
/// rewrite is less than `full_every` ago, only its mtime is set; otherwise (also when
/// that fails) it is written again.
fn refresh_file(
    path: &Path,
    text: &str,
    last: &mut Option<Written>,
    full_every: Duration,
) -> io::Result<()> {
    if let Some(written) = last.as_mut()
        && written.text == text
        && written.rewritten_at.elapsed() < full_every
        && is_unchanged(path, written)
        && let Ok(mtime) = touch(path)
    {
        written.mtime = mtime;
        return Ok(());
    }
    *last = None;
    *last = Some(write_file(path, text)?);
    Ok(())
}

/// Whether `path` is still the regular file `written` describes. Another write sets
/// its own mtime, a replaced or removed file has another inode or none.
fn is_unchanged(path: &Path, written: &Written) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| {
        meta.file_type().is_file()
            && meta.dev() == written.dev
            && meta.ino() == written.ino
            && meta.len() == written.len
            && mtime_of(&meta) == written.mtime
    })
}

/// Set the mtime of `path` to now, without following a symlink, and return it as
/// lstat reads it back (a file system may keep it coarser).
fn touch(path: &Path) -> io::Result<(i64, i64)> {
    let path_c = CString::new(path.as_os_str().as_bytes())?;
    let times = [
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_NOW,
        },
    ];
    // SAFETY: a valid C path and two timespecs, as utimensat takes them.
    let r = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            path_c.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(mtime_of(&std::fs::symlink_metadata(path)?))
}

/// This process as published in the heartbeat: readers tell from it whether the
/// watcher still runs, however late its heartbeat is.
static OWN_PROCESS: LazyLock<Option<ProcessId>> = LazyLock::new(ProcessId::current);

pub(crate) type ConfigStamp = Option<FileStamp>;

/// What tells that the config file changed, without reading it (see `FileStamp`).
/// A permission change counts, so a config that could not be read is read again
/// once it can be.
pub(crate) fn config_stamp() -> ConfigStamp {
    // Follows symlinks, so a linked config is watched through its target.
    FileStamp::of(&CONFIG_PATH)
}

/// Set when the watcher starts stopping: the heartbeat stops at once, so a restart
/// never mistakes the stopping process for the new one.
static STOPPING: AtomicBool = AtomicBool::new(false);

/// The watcher has no working event stream (published in the heartbeat).
static STREAM_DOWN: AtomicBool = AtomicBool::new(false);

// What `set_stream_down` last set on this thread, for tests (`STREAM_DOWN` is shared by
// the tests running in parallel).
#[cfg(test)]
thread_local! {
    pub(super) static SHOWN_DOWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Housekeeping runs of the event loop so far (at least one every
/// `HOUSEKEEPING_INTERVAL`, see `housekeeping`). While the count does not move, the
/// heartbeat stops, so a stuck event loop shows as a watcher that does not respond
/// (and restarting it replaces the process).
static LOOP_TICKS: AtomicU64 = AtomicU64::new(0);

/// How long the event loop may go without a tick before the heartbeat stops.
const LOOP_STALL: Duration = Duration::from_secs(10);

/// Spawn the heartbeat task: refresh the heartbeat file (with the applied config hash
/// held in `heartbeat`) at a regular interval while the event loop runs, and notify
/// `config_changed` when the config file looks different from `stamp` (taken before
/// the applied config was read, so no change in between is missed). Ends only once
/// the watcher stops.
pub(super) fn spawn_heartbeat_task(
    heartbeat: Arc<Mutex<String>>,
    config_changed: Arc<Notify>,
    mut stamp: ConfigStamp,
) -> JoinHandle<()> {
    let mut beat = Beat {
        heartbeat,
        dir: HEARTBEAT_PATH.parent().map(Path::to_path_buf),
        last: None,
        write_failing: false,
    };
    spawn(async move {
        let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_ticks = LOOP_TICKS.load(Ordering::Relaxed);
        let mut last_move = Instant::now();
        let mut stalled = false;
        loop {
            interval.tick().await;
            // Also while stalled, when nothing below reads it.
            if STOPPING.load(Ordering::Acquire) {
                return;
            }
            let ticks = LOOP_TICKS.load(Ordering::Relaxed);
            // Waiting to open a watch folder (also at startup, before the loop runs) is
            // not a stall: the heartbeat goes on and tells what the wait is for.
            if ticks != last_ticks || access::loop_waiting() {
                last_ticks = ticks;
                last_move = Instant::now();
                if std::mem::take(&mut stalled) {
                    info!("The event loop is running again.");
                }
            } else if !stalled && last_move.elapsed() > LOOP_STALL {
                stalled = true;
                warn!(
                    "The event loop has not run for {}s. The heartbeat stops until it does.",
                    LOOP_STALL.as_secs()
                );
            }
            let waiting = (!stalled).then(access::current_wait);
            let now;
            (beat, now) = off_workers(move || {
                let now = beat.tick(waiting);
                (beat, now)
            })
            .await;
            // Stopping: the file is gone and stays gone.
            let Some(now) = now else {
                return;
            };
            if now != stamp {
                stamp = now;
                config_changed.notify_one();
            }
        }
    })
}

/// The file work of the heartbeat task, run on the blocking pool (see `off_workers`).
struct Beat {
    /// The applied config hash; also held while the file is written or removed.
    heartbeat: Arc<Mutex<String>>,
    /// The cache folder, made again if removed.
    dir: Option<PathBuf>,
    last: Option<Written>,
    write_failing: bool,
}

impl Beat {
    /// Refresh the heartbeat file with the current wait (`waiting`; `None` while the
    /// event loop is stalled: no refresh then), and read the config file's stamp.
    /// `None` once the watcher is stopping.
    fn tick(&mut self, waiting: Option<Option<AccessWait>>) -> Option<ConfigStamp> {
        if let Some(waiting) = waiting {
            // Checked and written under the lock that stopping takes to remove the
            // file, so a write never lands after the removal.
            let hash = self.heartbeat.lock().unwrap_or_else(|e| e.into_inner());
            if STOPPING.load(Ordering::Acquire) {
                return None;
            }
            let text = heartbeat_text(&hash, waiting, STREAM_DOWN.load(Ordering::Acquire));
            let refresh = |last: &mut _| refresh_file(&HEARTBEAT_PATH, &text, last, FULL_REWRITE);
            let written = match refresh(&mut self.last) {
                // The cache folder was removed: make it again and write at once.
                Err(e) if e.kind() == io::ErrorKind::NotFound => match &self.dir {
                    Some(dir) => {
                        std::fs::create_dir_all(dir).and_then(|()| refresh(&mut self.last))
                    }
                    None => Err(e),
                },
                r => r,
            };
            match written {
                Ok(()) => {
                    if std::mem::take(&mut self.write_failing) {
                        info!("The heartbeat file is written again.");
                    }
                }
                Err(e) => {
                    if !std::mem::replace(&mut self.write_failing, true) {
                        warn!(
                            "Cannot write the heartbeat file ({}). The watcher shows as not responding until it can.",
                            e
                        );
                    }
                }
            }
        }
        Some(config_stamp())
    }
}

/// The heartbeat file text for the applied config `hash`.
pub(crate) fn heartbeat_text(hash: &str, waiting: Option<AccessWait>, stream_down: bool) -> String {
    HeartbeatInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        config_hash: hash.to_string(),
        process: *OWN_PROCESS,
        waiting,
        stream_down,
    }
    .to_text()
}

/// Publish whether the watcher has no working event stream (see `state::stream_down`).
pub(super) fn set_stream_down(down: bool) {
    STREAM_DOWN.store(down, Ordering::Release);
    #[cfg(test)]
    SHOWN_DOWN.set(down);
}

/// Count a tick of the event loop (see `LOOP_TICKS`).
pub(super) fn loop_tick() {
    LOOP_TICKS.fetch_add(1, Ordering::Relaxed);
}

/// Stop the heartbeat for good and remove its file, under the lock the heartbeat
/// task writes with, so no write lands after the removal.
pub(super) fn stop_heartbeat(heartbeat: &Mutex<String>) {
    let _heartbeat = heartbeat.lock().unwrap_or_else(|e| e.into_inner());
    STOPPING.store(true, Ordering::Release);
    let _ = std::fs::remove_file(&*HEARTBEAT_PATH);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_text_reads_back() {
        let wait = AccessWait::Folder("/Users/a/Desktop".into());
        let info = HeartbeatInfo::parse(&heartbeat_text("h", Some(wait.clone()), false)).unwrap();
        assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(info.config_hash, "h");
        assert_eq!(info.waiting, Some(wait));
        assert!(!info.stream_down);
        let info = HeartbeatInfo::parse(&heartbeat_text("h", None, true)).unwrap();
        assert_eq!(info.waiting, None);
        assert!(info.stream_down);
        // This process, which runs.
        let process = info.process.unwrap();
        assert_eq!(process.pid, std::process::id() as i32);
        assert_eq!(process.alive(), Some(true));
    }

    const HOUR: Duration = Duration::from_secs(3600);

    fn written(path: &Path) -> (u64, (i64, i64), String) {
        let meta = std::fs::symlink_metadata(path).unwrap();
        (
            meta.ino(),
            mtime_of(&meta),
            std::fs::read_to_string(path).unwrap(),
        )
    }

    fn pause() {
        // Long enough for a later mtime on any file system that keeps nanoseconds.
        std::thread::sleep(Duration::from_millis(10));
    }

    #[test]
    fn an_unchanged_heartbeat_is_only_touched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("heartbeat");
        let mut last = None;
        refresh_file(&path, "a\n", &mut last, HOUR).unwrap();
        let (ino, mtime, text) = written(&path);
        pause();
        refresh_file(&path, "a\n", &mut last, HOUR).unwrap();
        let (ino2, mtime2, text2) = written(&path);
        assert_eq!((ino2, text2.as_str()), (ino, text.as_str()));
        assert!(mtime2 > mtime);
        assert_eq!(last.as_ref().unwrap().mtime, mtime2);
        // Recorded as read back, so the next refresh still sees our file.
        pause();
        refresh_file(&path, "a\n", &mut last, HOUR).unwrap();
        assert_eq!(written(&path).0, ino);
    }

    #[test]
    fn a_changed_text_is_written_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("heartbeat");
        let mut last = None;
        refresh_file(&path, "a\n", &mut last, HOUR).unwrap();
        let ino = written(&path).0;
        refresh_file(&path, "b\n", &mut last, HOUR).unwrap();
        let (ino2, _, text) = written(&path);
        assert_ne!(ino2, ino);
        assert_eq!(text, "b\n");
    }

    #[test]
    fn a_file_changed_by_others_is_written_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("heartbeat");
        let mut last = None;
        refresh_file(&path, "ours\n", &mut last, HOUR).unwrap();
        // Removed.
        std::fs::remove_file(&path).unwrap();
        refresh_file(&path, "ours\n", &mut last, HOUR).unwrap();
        assert_eq!(written(&path).2, "ours\n");
        // Overwritten in place with text of the same length.
        pause();
        std::fs::write(&path, "them\n").unwrap();
        refresh_file(&path, "ours\n", &mut last, HOUR).unwrap();
        assert_eq!(written(&path).2, "ours\n");
        // Replaced by a symlink: the path gets our file, the link's target is untouched.
        let target = dir.path().join("target");
        std::fs::write(&target, "other\n").unwrap();
        let target_mtime = written(&target).1;
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        pause();
        refresh_file(&path, "ours\n", &mut last, HOUR).unwrap();
        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_file()
        );
        assert_eq!(written(&path).2, "ours\n");
        let (_, mtime, text) = written(&target);
        assert_eq!((mtime, text.as_str()), (target_mtime, "other\n"));
    }

    #[test]
    fn the_heartbeat_is_written_in_full_now_and_then() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("heartbeat");
        let mut last = None;
        refresh_file(&path, "a\n", &mut last, Duration::ZERO).unwrap();
        let ino = written(&path).0;
        refresh_file(&path, "a\n", &mut last, Duration::ZERO).unwrap();
        assert_ne!(written(&path).0, ino);
    }

    #[test]
    fn a_missing_folder_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gone/heartbeat");
        let mut last = None;
        let e = refresh_file(&path, "a\n", &mut last, HOUR).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert!(last.is_none());
    }
}
