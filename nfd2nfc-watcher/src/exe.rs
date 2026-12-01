//! The executable this process runs: the path it was started with and the file that
//! path led to at start. Taken once, before anything else, so the build id and the
//! binary watchdog agree on which file is "this build".

use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Identity of an executable file: which file it is and which contents it has
/// (a file rewritten in place keeps its inode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExeStamp {
    pub dev: u64,
    pub ino: u64,
    pub len: u64,
    pub mtime: i64,
    pub mtime_nsec: i64,
}

impl ExeStamp {
    pub fn of(meta: &Metadata) -> ExeStamp {
        ExeStamp {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
        }
    }

    /// The file `path` leads to now (symlinks followed).
    pub fn read(path: &Path) -> std::io::Result<ExeStamp> {
        std::fs::metadata(path).map(|m| ExeStamp::of(&m))
    }
}

static START: OnceLock<Option<(PathBuf, ExeStamp)>> = OnceLock::new();

/// Record the executable. Call when the process starts.
pub fn init() {
    START.get_or_init(|| {
        // The path as started (for the service, the one in the plist), not resolved:
        // a Homebrew opt link keeps leading to the installed version.
        let path = std::env::current_exe().ok()?;
        let stamp = ExeStamp::read(&path).ok()?;
        Some((path, stamp))
    });
}

/// The path this process was started with, if `init` could determine it.
pub fn path() -> Option<&'static Path> {
    START.get()?.as_ref().map(|(p, _)| p.as_path())
}

/// The file that path led to when the process started.
pub fn start_stamp() -> Option<ExeStamp> {
    START.get()?.as_ref().map(|(_, s)| *s)
}
