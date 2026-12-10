//! Read a folder only if it is still the one that was checked.
//!
//! A walk checks a folder (device, inode, not a symlink) when it finds it and reads
//! it later. In between, the folder can be replaced by a symlink to somewhere else,
//! or moved away and a symlink put in its place. Reading by path would then follow
//! the symlink and convert names outside the watched folder or inside a protected
//! one. Here the folder is first looked at and then opened without following any
//! symlink in the path, and compared with what was checked before anything is read
//! (so another folder is never taken for a dataless one).
//!
//! A caller that needs only some items says which while the folder is read
//! (`read_dir_checked_keeping`): the names it leaves out are never copied, so a
//! folder of many items it does not need costs no memory for them.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// `st_flags` bit of a dataless file or folder (contents not downloaded yet).
pub(crate) const SF_DATALESS: u32 = 0x4000_0000;

/// `fstatat` flag: fail if a symlink is met anywhere in the path. Not in the `libc`
/// crate.
const AT_SYMLINK_NOFOLLOW_ANY: libc::c_int = 0x0800;

/// One item in a folder.
#[derive(Debug, Clone)]
pub(crate) struct DirItem {
    pub name: OsString,
    /// A real folder (symlinks are not folders here).
    pub is_dir: bool,
}

#[derive(Debug)]
pub(crate) enum DirRead {
    /// The items read (with `read_dir_checked_keeping`, only those it kept).
    Items(Vec<DirItem>),
    /// Gone, no longer a folder, reached through a symlink, or another folder now.
    Changed,
    /// Contents not downloaded (iCloud placeholder); not read so it stays that way.
    Dataless,
}

/// Read the folder at `path` if it is still the folder `(dev, ino)`.
pub(crate) fn read_dir_checked(path: &Path, dev: u64, ino: u64) -> io::Result<DirRead> {
    read_dir_checked_keeping(path, dev, ino, |_, _| true)
}

/// [`read_dir_checked`], keeping only the items for which `keep(name, is_dir)` is
/// true. `keep` is called once for every item read (never for `.` and `..`); a name
/// it leaves out is not copied.
pub(crate) fn read_dir_checked_keeping(
    path: &Path,
    dev: u64,
    ino: u64,
    keep: impl FnMut(&OsStr, bool) -> bool,
) -> io::Result<DirRead> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // Decide about dataless folders before opening anything: manual conversion
    // runs without the watcher's no-materialize I/O policy.
    match stat_nofollow_any(&c_path) {
        Ok(st) => {
            if let Some(verdict) = verdict(&st, dev, ino) {
                return Ok(verdict);
            }
        }
        Err(e) if is_gone(&e) => return Ok(DirRead::Changed),
        Err(e) => return Err(e),
    }
    let fd = match open_dir(&c_path) {
        Ok(fd) => fd,
        Err(e) if is_gone(&e) => return Ok(DirRead::Changed),
        Err(e) => return Err(e),
    };
    // From here on the folder is closed by the guard.
    let dir = OpenDir::from_fd(fd)?;
    if let Some(verdict) = verdict(&dir.stat()?, dev, ino) {
        return Ok(verdict);
    }
    dir.read_all(keep).map(DirRead::Items)
}

/// `lstat` that follows no symlink anywhere in the path. Where the flag is not known
/// (`EINVAL` before macOS 11), a plain `lstat`.
fn stat_nofollow_any(path: &CStr) -> io::Result<libc::stat> {
    let stat_with = |flags| {
        // SAFETY: `stat` is a plain C struct; all-zero is a valid value.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `path` is a valid NUL-terminated C string and `st` is writable.
        let rc = unsafe { libc::fstatat(libc::AT_FDCWD, path.as_ptr(), &mut st, flags) };
        if rc == 0 {
            Ok(st)
        } else {
            Err(io::Error::last_os_error())
        }
    };
    match stat_with(AT_SYMLINK_NOFOLLOW_ANY) {
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) => stat_with(libc::AT_SYMLINK_NOFOLLOW),
        result => result,
    }
}

/// What a folder's own metadata says before it is read (`None`: read it). Another
/// item than the one checked is `Changed`, even when its contents are not downloaded.
fn verdict(st: &libc::stat, dev: u64, ino: u64) -> Option<DirRead> {
    if st.st_mode & libc::S_IFMT != libc::S_IFDIR || st.st_dev as u64 != dev || st.st_ino != ino {
        Some(DirRead::Changed)
    } else if st.st_flags & SF_DATALESS != 0 {
        Some(DirRead::Dataless)
    } else {
        None
    }
}

/// Whether `e` means the item is not there (any more): missing, a folder on the
/// way is no longer a folder, or the path now goes through a symlink.
pub(crate) fn is_gone(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
    )
}

/// Open a folder without following symlinks anywhere in the path. Falls back to
/// checking only the last component where `O_NOFOLLOW_ANY` is not known.
fn open_dir(path: &CStr) -> io::Result<libc::c_int> {
    let base = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: `path` is a valid NUL-terminated C string.
    let fd = unsafe { libc::open(path.as_ptr(), base | libc::O_NOFOLLOW_ANY) };
    if fd >= 0 {
        return Ok(fd);
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() != Some(libc::EINVAL) {
        return Err(err);
    }
    // SAFETY: as above.
    let fd = unsafe { libc::open(path.as_ptr(), base | libc::O_NOFOLLOW) };
    if fd >= 0 {
        Ok(fd)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// An open directory stream, closed on drop.
struct OpenDir(*mut libc::DIR);

impl OpenDir {
    /// Take ownership of `fd` (closed on failure too).
    fn from_fd(fd: libc::c_int) -> io::Result<Self> {
        // SAFETY: `fd` is an open descriptor we own; on success the stream owns it.
        let dirp = unsafe { libc::fdopendir(fd) };
        if dirp.is_null() {
            let err = io::Error::last_os_error();
            // SAFETY: `fdopendir` failed, so `fd` is still ours to close.
            unsafe { libc::close(fd) };
            return Err(err);
        }
        Ok(Self(dirp))
    }

    fn fd(&self) -> libc::c_int {
        // SAFETY: `self.0` is an open directory stream until drop.
        unsafe { libc::dirfd(self.0) }
    }

    fn stat(&self) -> io::Result<libc::stat> {
        // SAFETY: `stat` is a plain C struct; all-zero is a valid value.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `st` is writable and the descriptor is open.
        if unsafe { libc::fstat(self.fd(), &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(st)
    }

    fn read_all(&self, mut keep: impl FnMut(&OsStr, bool) -> bool) -> io::Result<Vec<DirItem>> {
        let mut out = Vec::new();
        loop {
            // SAFETY: `__error` returns this thread's errno location.
            unsafe { *libc::__error() = 0 };
            // SAFETY: `self.0` is an open directory stream.
            let ent = unsafe { libc::readdir(self.0) };
            if ent.is_null() {
                // SAFETY: as above, read right after `readdir` on the same thread.
                let errno = unsafe { *libc::__error() };
                if errno != 0 {
                    return Err(io::Error::from_raw_os_error(errno));
                }
                return Ok(out);
            }
            // SAFETY: a non-null `readdir` result points to a valid entry until the next
            // `readdir` or `closedir` on this stream, and `d_name` holds `d_namlen`
            // bytes. The borrow ends within this iteration (`is_dir_at` and `keep`
            // touch no stream), and a kept name is copied before the next call.
            let (bytes, d_type) = unsafe {
                let ent = &*ent;
                let bytes: &[u8] = std::slice::from_raw_parts(
                    ent.d_name.as_ptr() as *const u8,
                    ent.d_namlen as usize,
                );
                (bytes, ent.d_type)
            };
            let name = OsStr::from_bytes(bytes);
            if name == "." || name == ".." {
                continue;
            }
            let is_dir = match d_type {
                libc::DT_DIR => true,
                libc::DT_UNKNOWN => self.is_dir_at(name),
                _ => false,
            };
            if keep(name, is_dir) {
                out.push(DirItem {
                    name: name.to_os_string(),
                    is_dir,
                });
            }
        }
    }

    /// Whether `name` inside this folder is a folder (not following symlinks).
    fn is_dir_at(&self, name: &OsStr) -> bool {
        let Ok(c_name) = CString::new(name.as_bytes()) else {
            return false;
        };
        // SAFETY: `stat` is a plain C struct; all-zero is a valid value.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: the descriptor is open, `c_name` is a valid C string and `st` is
        // writable.
        let rc = unsafe {
            libc::fstatat(
                self.fd(),
                c_name.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        rc == 0 && st.st_mode & libc::S_IFMT == libc::S_IFDIR
    }
}

impl Drop for OpenDir {
    fn drop(&mut self) {
        // SAFETY: `self.0` is open and closed only here.
        unsafe { libc::closedir(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use tempfile::TempDir;

    fn ids(p: &Path) -> (u64, u64) {
        let m = fs::symlink_metadata(p).unwrap();
        (m.dev(), m.ino())
    }

    fn names(r: DirRead) -> Vec<(String, bool)> {
        let DirRead::Items(items) = r else {
            panic!("expected items, got {r:?}");
        };
        let mut v: Vec<_> = items
            .into_iter()
            .map(|i| (i.name.to_string_lossy().into_owned(), i.is_dir))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn reads_the_checked_folder() {
        let t = TempDir::new().unwrap();
        let root = fs::canonicalize(t.path()).unwrap();
        fs::create_dir(root.join("d")).unwrap();
        fs::write(root.join("f"), "").unwrap();
        std::os::unix::fs::symlink(root.join("d"), root.join("l")).unwrap();
        let (dev, ino) = ids(&root);
        assert_eq!(
            names(read_dir_checked(&root, dev, ino).unwrap()),
            vec![
                ("d".to_string(), true),
                ("f".to_string(), false),
                ("l".to_string(), false)
            ]
        );
    }

    /// `keep` sees every item but `.` and `..`, with its type, and only what it
    /// keeps is returned.
    #[test]
    fn keeping_filters_while_reading() {
        let t = TempDir::new().unwrap();
        let root = fs::canonicalize(t.path()).unwrap();
        fs::create_dir(root.join("d")).unwrap();
        fs::write(root.join("f"), "").unwrap();
        std::os::unix::fs::symlink(root.join("d"), root.join("l")).unwrap();
        let (dev, ino) = ids(&root);
        let mut seen = Vec::new();
        let read = read_dir_checked_keeping(&root, dev, ino, |name, is_dir| {
            seen.push((name.to_string_lossy().into_owned(), is_dir));
            name != "f"
        })
        .unwrap();
        seen.sort();
        assert_eq!(
            seen,
            vec![
                ("d".to_string(), true),
                ("f".to_string(), false),
                ("l".to_string(), false)
            ]
        );
        assert_eq!(
            names(read),
            vec![("d".to_string(), true), ("l".to_string(), false)]
        );
    }

    #[test]
    fn refuses_symlinks_and_other_folders() {
        let t = TempDir::new().unwrap();
        let root = fs::canonicalize(t.path()).unwrap();
        let a = root.join("a");
        fs::create_dir(&a).unwrap();
        fs::create_dir(a.join("b")).unwrap();
        let (dev, ino_a) = ids(&a);
        let (_, ino_b) = ids(&a.join("b"));

        // Moved away and a symlink put in its place: same inode at the end of the
        // link, but the path goes through a symlink.
        fs::rename(&a, root.join("moved")).unwrap();
        std::os::unix::fs::symlink(root.join("moved"), &a).unwrap();
        assert!(matches!(
            read_dir_checked(&a, dev, ino_a).unwrap(),
            DirRead::Changed
        ));
        // A symlink in the middle of the path.
        assert!(matches!(
            read_dir_checked(&a.join("b"), dev, ino_b).unwrap(),
            DirRead::Changed
        ));
        // Not even looked at through it (a dataless folder there is not ours either).
        let c = |p: &Path| CString::new(p.as_os_str().as_bytes()).unwrap();
        let err = stat_nofollow_any(&c(&a.join("b"))).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP));
        assert!(is_gone(&err));
        let st = stat_nofollow_any(&c(&root.join("moved").join("b"))).unwrap();
        assert_eq!(st.st_ino, ino_b);
        // Another folder at the same path.
        fs::remove_file(&a).unwrap();
        fs::create_dir(&a).unwrap();
        assert!(matches!(
            read_dir_checked(&a, dev, ino_a).unwrap(),
            DirRead::Changed
        ));
        // Gone, or a file now.
        fs::remove_dir(&a).unwrap();
        assert!(matches!(
            read_dir_checked(&a, dev, ino_a).unwrap(),
            DirRead::Changed
        ));
        fs::write(&a, "").unwrap();
        assert!(matches!(
            read_dir_checked(&a, dev, ino_a).unwrap(),
            DirRead::Changed
        ));
    }

    /// Another folder is `Changed` even when its contents are not downloaded.
    #[test]
    fn verdict_checks_identity_before_dataless() {
        // SAFETY: `stat` is a plain C struct; all-zero is a valid value.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        st.st_mode = libc::S_IFDIR;
        st.st_dev = 1;
        st.st_ino = 2;
        st.st_flags = SF_DATALESS;
        assert!(matches!(verdict(&st, 1, 3), Some(DirRead::Changed)));
        assert!(matches!(verdict(&st, 1, 2), Some(DirRead::Dataless)));
        st.st_flags = 0;
        assert!(verdict(&st, 1, 2).is_none());
        st.st_mode = libc::S_IFREG;
        assert!(matches!(verdict(&st, 1, 2), Some(DirRead::Changed)));
    }

    /// The fallback for file systems that give no type in readdir (`DT_UNKNOWN`).
    #[test]
    fn type_lookup_does_not_follow_symlinks() {
        let t = TempDir::new().unwrap();
        let root = fs::canonicalize(t.path()).unwrap();
        fs::create_dir(root.join("d")).unwrap();
        fs::write(root.join("f"), "").unwrap();
        std::os::unix::fs::symlink(root.join("d"), root.join("l")).unwrap();
        let c_root = CString::new(root.as_os_str().as_bytes()).unwrap();
        let dir = OpenDir::from_fd(open_dir(&c_root).unwrap()).unwrap();
        assert!(dir.is_dir_at(OsStr::new("d")));
        assert!(!dir.is_dir_at(OsStr::new("f")));
        assert!(!dir.is_dir_at(OsStr::new("l")));
        assert!(!dir.is_dir_at(OsStr::new("missing")));
    }

    /// Canonical paths of system locations open without tripping over symlinks.
    #[test]
    fn opens_canonical_system_paths() {
        for p in ["/private/tmp", "/Users", "/"] {
            let c = crate::utils::prefer_firmlink_path(fs::canonicalize(p).unwrap());
            let (dev, ino) = ids(&c);
            assert!(
                matches!(read_dir_checked(&c, dev, ino), Ok(DirRead::Items(_))),
                "{}",
                c.display()
            );
        }
        let home = fs::canonicalize(&*crate::constants::HOME_DIR).unwrap();
        let (dev, ino) = ids(&home);
        assert!(matches!(
            read_dir_checked(&home, dev, ino),
            Ok(DirRead::Items(_))
        ));
    }
}
