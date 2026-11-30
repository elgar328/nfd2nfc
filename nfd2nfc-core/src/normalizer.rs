use crate::protect::ProtectRules;
use log::warn;
use once_cell::sync::Lazy;
use rayon::prelude::*;
use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use thiserror::Error;
use unicode_normalization::{UnicodeNormalization, is_nfc, is_nfd};

/// Target normalization form for filename conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::upper_case_acronyms)]
pub enum NormalizationTarget {
    NFC,
    NFD,
}

impl std::fmt::Display for NormalizationTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NormalizationTarget::NFC => write!(f, "NFC"),
            NormalizationTarget::NFD => write!(f, "NFD"),
        }
    }
}

impl NormalizationTarget {
    /// Convert a filename to this normalization form.
    pub fn convert(&self, name: &str) -> String {
        match self {
            NormalizationTarget::NFC => name.nfc().collect(),
            NormalizationTarget::NFD => name.nfd().collect(),
        }
    }

    /// Check if a name needs conversion to this normalization form.
    pub fn needs_conversion(&self, name: &str) -> bool {
        match self {
            NormalizationTarget::NFC => !is_nfc(name),
            NormalizationTarget::NFD => !is_nfd(name),
        }
    }
}

/// Errors that can occur during normalization operations.
#[derive(Debug, Error)]
pub enum NormalizerError {
    #[error("Invalid file/folder name: {0}")]
    InvalidName(String),

    #[error("Failed to rename '{from}' to '{to}': {source}")]
    RenameError {
        from: String,
        to: String,
        source: std::io::Error,
    },

    #[error("Failed to read directory '{0}': {1}")]
    ReadDirError(String, std::io::Error),

    #[error("Failed to open file '{0}': {1}")]
    OpenError(String, std::io::Error),

    #[error("Failed to convert path to UTF-8")]
    Utf8Error,

    #[error("Not renamed '{0}': {1}")]
    NotRenamed(String, SkipReason),
}

impl NormalizerError {
    pub fn is_not_found(&self) -> bool {
        matches!(self, NormalizerError::OpenError(_, e) if e.kind() == std::io::ErrorKind::NotFound)
    }
}

/// Result of a single file/folder name conversion.
#[derive(Debug)]
pub struct ConversionResult {
    pub from: PathBuf,
    pub to: PathBuf,
}

/// Error that occurred during conversion of a single entry (non-fatal in batch).
#[derive(Debug)]
pub struct ConversionError {
    pub path: PathBuf,
    pub error: String,
}

/// Result of a directory conversion operation.
#[derive(Debug)]
pub struct DirectoryResult {
    pub converted: Vec<ConversionResult>,
    pub errors: Vec<ConversionError>,
    /// Protected items that were left untouched (not renamed, not descended into).
    pub skipped: Vec<PathBuf>,
}

/// Get the actual file name as stored on disk.
///
/// Filesystem events may report a name in a different Unicode normalization form
/// than the one stored on disk. This reads the stored name with `getattrlist`
/// without following symlinks and without opening the item, so a symlink keeps its
/// own name, a FIFO cannot block, and a cloud placeholder is not downloaded.
pub fn get_actual_file_name(path: &Path) -> Result<String, NormalizerError> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| NormalizerError::InvalidName(path.display().to_string()))?;

    // SAFETY: attrlist is a plain C struct; all-zero is a valid empty request.
    let mut request: libc::attrlist = unsafe { std::mem::zeroed() };
    request.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
    request.commonattr = libc::ATTR_CMN_NAME;

    /// u32 total length + attrreference_t + the name (NAME_MAX UTF-8 bytes + NUL).
    #[repr(C, align(8))]
    struct NameBuf([u8; 4 + 8 + 1024 + 8]);
    let mut buf = NameBuf([0; 4 + 8 + 1024 + 8]);

    // SAFETY: the pointers are valid for the given sizes for the whole call.
    let ret = unsafe {
        libc::getattrlist(
            c_path.as_ptr(),
            (&mut request as *mut libc::attrlist).cast(),
            buf.0.as_mut_ptr().cast(),
            buf.0.len(),
            libc::FSOPT_NOFOLLOW,
        )
    };
    if ret != 0 {
        return Err(NormalizerError::OpenError(
            path.display().to_string(),
            std::io::Error::last_os_error(),
        ));
    }

    // Layout: total length (u32), then attrreference_t { offset: i32, length: u32 },
    // whose offset is relative to the attrreference_t itself.
    let invalid = || NormalizerError::InvalidName(path.display().to_string());
    let ref_start = 4usize;
    let offset = i32::from_ne_bytes(buf.0[4..8].try_into().map_err(|_| invalid())?);
    let length = u32::from_ne_bytes(buf.0[8..12].try_into().map_err(|_| invalid())?);
    let start = usize::try_from(offset)
        .ok()
        .and_then(|o| ref_start.checked_add(o))
        .ok_or_else(invalid)?;
    let end = start.checked_add(length as usize).ok_or_else(invalid)?;
    let bytes = buf.0.get(start..end).ok_or_else(invalid)?;
    let name = CStr::from_bytes_until_nul(bytes).map_err(|_| invalid())?;
    name.to_str()
        .map(str::to_string)
        .map_err(|_| NormalizerError::Utf8Error)
}

/// Why a rename was not done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// A different item already has the converted name (normalization-sensitive volume).
    TargetExists,
    /// HFS+ always stores names decomposed, so the rename would change nothing.
    Hfs,
    /// Case-sensitive APFS keeps a name in the form it was created in: renaming it to
    /// another Unicode form of the same name changes nothing.
    CaseSensitive,
    /// The volume reported success but still shows the old form of the name (exFAT,
    /// FAT and UDF show names decomposed on macOS whatever is stored).
    NotKept,
}

impl std::fmt::Display for SkipReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            SkipReason::TargetExists => "a different item already has the converted name",
            SkipReason::Hfs => "HFS+ volumes always store names decomposed",
            SkipReason::CaseSensitive => {
                "case-sensitive APFS volumes keep names in the form they were created in"
            }
            SkipReason::NotKept => "the volume still shows the name decomposed after renaming",
        })
    }
}

/// Result of [`rename_checked`].
#[derive(Debug)]
pub enum RenameOutcome {
    Renamed(PathBuf),
    Skipped(SkipReason),
    /// The item no longer exists.
    Gone,
    Failed(std::io::Error),
}

/// A mounted volume, as told apart by the cache: device numbers can be reused by
/// the next volume mounted, so the type and mount point are part of the key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct VolumeKey {
    dev: u64,
    fstype: String,
    mount: PathBuf,
}

/// What renaming does on a volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VolumeKind {
    Normal,
    Hfs,
    CaseSensitive,
    /// A rename reported success but the volume kept the old name.
    NotKept,
}

impl VolumeKind {
    fn skip_reason(self) -> Option<SkipReason> {
        match self {
            VolumeKind::Normal => None,
            VolumeKind::Hfs => Some(SkipReason::Hfs),
            VolumeKind::CaseSensitive => Some(SkipReason::CaseSensitive),
            VolumeKind::NotKept => Some(SkipReason::NotKept),
        }
    }
}

/// Volumes already looked up.
static VOLUMES: Lazy<Mutex<HashMap<VolumeKey, VolumeKind>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// The volume holding `dir` (on device `dev`), or `None` if it cannot be told.
struct Volume {
    key: VolumeKey,
    /// Mounted from this computer (not over the network).
    local: bool,
}

fn volume_of(dev: u64, dir: &Path) -> Option<Volume> {
    let c_dir = CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: statfs is a plain C struct filled by the call.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: c_dir is a valid C string and st is writable.
    if unsafe { libc::statfs(c_dir.as_ptr(), &mut st) } != 0 {
        return None;
    }
    // SAFETY: both names are NUL-terminated by the kernel.
    let (fstype, mount) = unsafe {
        (
            CStr::from_ptr(st.f_fstypename.as_ptr()),
            CStr::from_ptr(st.f_mntonname.as_ptr()),
        )
    };
    Some(Volume {
        key: VolumeKey {
            dev,
            fstype: fstype.to_string_lossy().into_owned(),
            mount: PathBuf::from(std::ffi::OsStr::from_bytes(mount.to_bytes())),
        },
        local: st.f_flags & libc::MNT_LOCAL as u32 != 0,
    })
}

fn is_case_sensitive(dir: &Path) -> bool {
    let Ok(c_dir) = CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: c_dir is a valid C string.
    unsafe { libc::pathconf(c_dir.as_ptr(), libc::_PC_CASE_SENSITIVE) == 1 }
}

fn warn_volume(volume: &VolumeKey, kind: VolumeKind) {
    let what = match kind {
        VolumeKind::Normal => return,
        VolumeKind::Hfs => "an HFS+ volume, which always stores names decomposed",
        VolumeKind::CaseSensitive => {
            "a case-sensitive APFS volume, which keeps names in the form they were created in"
        }
        VolumeKind::NotKept => "a volume that still shows names decomposed after renaming",
    };
    warn!(
        "{} ({}) is {}. Names on this volume are not converted.",
        crate::utils::abbreviate_home_path(&volume.mount),
        volume.fstype,
        what
    );
}

/// What renaming does on `volume`, looked up once per volume. APFS is asked every
/// time (cheap): a disk image mounted at the same place can get the same key with
/// other settings.
fn volume_kind(volume: &Volume, dir: &Path) -> VolumeKind {
    let apfs = (volume.key.fstype == "apfs").then(|| {
        if is_case_sensitive(dir) {
            VolumeKind::CaseSensitive
        } else {
            VolumeKind::Normal
        }
    });
    let mut cache = VOLUMES.lock().unwrap_or_else(|e| e.into_inner());
    let cached = cache.get(&volume.key).copied();
    let kind = match (apfs, cached) {
        (Some(kind), _) => kind,
        (None, Some(kind)) => return kind,
        (None, None) if volume.key.fstype == "hfs" => VolumeKind::Hfs,
        (None, None) => VolumeKind::Normal,
    };
    if cached != Some(kind) {
        warn_volume(&volume.key, kind);
        cache.insert(volume.key.clone(), kind);
    }
    kind
}

/// Remember that `volume` keeps old names. Only for local volumes other than APFS:
/// on APFS a mismatch means someone else renamed the item in between, and over the
/// network it may be a stale client cache.
fn learn_not_kept(volume: &Volume) {
    if !volume.local || volume.key.fstype == "apfs" {
        return;
    }
    let mut cache = VOLUMES.lock().unwrap_or_else(|e| e.into_inner());
    if cache.insert(volume.key.clone(), VolumeKind::NotKept) != Some(VolumeKind::NotKept) {
        warn_volume(&volume.key, VolumeKind::NotKept);
    }
}

/// Whether the volume now stores `new_name` (rather than `old_name`) in `dir`, or
/// `None` if that cannot be told. APFS reports stored names through getattrlist;
/// other file systems (exFAT, FAT) may echo the name that was looked up, so their
/// directory listing is read instead.
fn name_kept(dir: &Path, old_name: &std::ffi::OsStr, new_name: &str, apfs: bool) -> Option<bool> {
    if apfs {
        return get_actual_file_name(&dir.join(new_name))
            .ok()
            .map(|n| n == new_name);
    }
    let mut old_seen = false;
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let name = entry.file_name();
        if name.as_bytes() == new_name.as_bytes() {
            return Some(true);
        }
        old_seen |= name == old_name;
    }
    old_seen.then_some(false)
}

/// Rename `path` to `new_name` in the same directory, unless that would overwrite a
/// different item or do nothing (HFS+, case-sensitive APFS, volumes found to keep
/// old names). After a rename the stored name is checked, because some volumes
/// report success without changing it.
///
/// On APFS, names that differ only in Unicode normalization refer to the same item,
/// so the target lookup finds `path` itself and the rename goes ahead.
pub fn rename_checked(path: &Path, new_name: &str) -> RenameOutcome {
    let (Some(dir), Some(old_name)) = (path.parent(), path.file_name()) else {
        return RenameOutcome::Gone;
    };
    let new_path = dir.join(new_name);
    // A bare name lives in the current folder.
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let source = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return RenameOutcome::Gone,
        Err(e) => return RenameOutcome::Failed(e),
    };
    let volume = volume_of(source.dev(), dir);
    if let Some(reason) = volume
        .as_ref()
        .and_then(|v| volume_kind(v, dir).skip_reason())
    {
        return RenameOutcome::Skipped(reason);
    }
    if let Ok(target) = fs::symlink_metadata(&new_path)
        && (target.dev(), target.ino()) != (source.dev(), source.ino())
    {
        return RenameOutcome::Skipped(SkipReason::TargetExists);
    }
    match fs::rename(path, &new_path) {
        Ok(()) => {
            let apfs = volume.as_ref().is_some_and(|v| v.key.fstype == "apfs");
            if name_kept(dir, old_name, new_name, apfs) == Some(false) {
                if let Some(v) = &volume {
                    learn_not_kept(v);
                }
                return RenameOutcome::Skipped(SkipReason::NotKept);
            }
            RenameOutcome::Renamed(new_path)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => RenameOutcome::Gone,
        Err(e) => RenameOutcome::Failed(e),
    }
}

/// Normalize a single file/folder name to the target normalization form.
///
/// This function uses `get_actual_file_name` to get the real filename from disk,
/// then renames it if conversion is needed.
pub fn normalize_single_file(
    target_path: &Path,
    target: NormalizationTarget,
) -> Result<Option<ConversionResult>, NormalizerError> {
    // `dir/..` or `.` name no item of their own: work on the folder they lead to.
    let resolved;
    let target_path = if target_path.file_name().is_none() {
        resolved = fs::canonicalize(target_path)
            .map_err(|e| NormalizerError::OpenError(target_path.display().to_string(), e))?;
        resolved.as_path()
    } else {
        target_path
    };
    let actual_name = get_actual_file_name(target_path)?;

    if !target.needs_conversion(&actual_name) {
        return Ok(None);
    }

    let new_name = target.convert(&actual_name);
    let actual_path = target_path.with_file_name(&actual_name);

    match rename_checked(&actual_path, &new_name) {
        RenameOutcome::Renamed(new_path) => Ok(Some(ConversionResult {
            from: actual_path,
            to: new_path,
        })),
        RenameOutcome::Skipped(reason) => Err(NormalizerError::NotRenamed(
            actual_path.display().to_string(),
            reason,
        )),
        RenameOutcome::Gone => Err(NormalizerError::OpenError(
            actual_path.display().to_string(),
            std::io::Error::from(std::io::ErrorKind::NotFound),
        )),
        RenameOutcome::Failed(e) => Err(NormalizerError::RenameError {
            from: actual_path.display().to_string(),
            to: target_path.with_file_name(&new_name).display().to_string(),
            source: e,
        }),
    }
}

/// Outcome of processing a single directory entry.
enum EntryOutcome {
    /// Rename result (or nothing to do), plus a subdirectory to recurse into.
    Processed(
        Result<Option<ConversionResult>, ConversionError>,
        Option<PathBuf>,
    ),
    /// Skipped because a protect pattern matched (not renamed, not descended).
    Protected(PathBuf),
}

/// Process a single directory entry: rename if needed, return subdirectory path for recursion.
fn process_entry(
    entry: &fs::DirEntry,
    target: NormalizationTarget,
    target_folder: &Path,
    recursive: bool,
    protect: &ProtectRules,
) -> EntryOutcome {
    let path = entry.path();

    let name = match path.file_name() {
        Some(n) => n,
        None => return EntryOutcome::Processed(Ok(None), None),
    };

    if name == "." || name == ".." {
        return EntryOutcome::Processed(Ok(None), None);
    }

    if protect.check(target_folder, &path).is_some() {
        return EntryOutcome::Protected(path);
    }

    let original_name = name.to_string_lossy();

    let (result, new_path) = if target.needs_conversion(&original_name) {
        let new_name = target.convert(&original_name);
        match rename_checked(&path, &new_name) {
            RenameOutcome::Renamed(renamed_path) => (
                Ok(Some(ConversionResult {
                    from: path.clone(),
                    to: renamed_path.clone(),
                })),
                renamed_path,
            ),
            RenameOutcome::Gone => return EntryOutcome::Processed(Ok(None), None),
            RenameOutcome::Skipped(reason) => (
                Err(ConversionError {
                    path: path.clone(),
                    error: reason.to_string(),
                }),
                path,
            ),
            RenameOutcome::Failed(e) => (
                Err(ConversionError {
                    path: path.clone(),
                    error: e.to_string(),
                }),
                path,
            ),
        }
    } else {
        (Ok(None), path)
    };

    // Check if we should recurse into this directory
    if !(recursive && new_path.is_dir()) {
        return EntryOutcome::Processed(result, None);
    }
    let metadata = match fs::symlink_metadata(&new_path) {
        Ok(m) => m,
        Err(_) => return EntryOutcome::Processed(result, None),
    };
    if metadata.file_type().is_symlink() || !is_same_filesystem(target_folder, &new_path) {
        return EntryOutcome::Processed(result, None);
    }
    EntryOutcome::Processed(result, Some(new_path))
}

/// Normalize filenames in a directory to the target normalization form.
///
/// If `recursive` is true, subdirectories are also processed.
/// Symlinks and directories on different filesystems are skipped.
/// Items matching `protect` (judged relative to `target_folder`) are neither renamed
/// nor descended into; they are reported in `skipped`. Pass `ProtectRules::empty()`
/// to disable protection.
pub fn normalize_directory(
    target_folder: &Path,
    recursive: bool,
    target: NormalizationTarget,
    protect: &ProtectRules,
) -> Result<DirectoryResult, NormalizerError> {
    let mut converted = Vec::new();
    let mut errors = Vec::new();
    let mut skipped = Vec::new();

    // Walk from the canonical path so that path patterns (stored canonically) match
    // even for relative or symlinked targets.
    let root = fs::canonicalize(target_folder)
        .map_err(|e| NormalizerError::ReadDirError(target_folder.display().to_string(), e))?;
    let target_folder = root.as_path();

    let mut queue = VecDeque::new();
    queue.push_back(target_folder.to_path_buf());

    while let Some(current_dir) = queue.pop_front() {
        let entries: Vec<_> = match fs::read_dir(&current_dir) {
            Ok(entries) => entries.filter_map(|entry| entry.ok()).collect(),
            Err(e) => {
                errors.push(ConversionError {
                    path: current_dir,
                    error: e.to_string(),
                });
                continue;
            }
        };

        let results: Vec<_> = entries
            .par_iter()
            .map(|entry| process_entry(entry, target, target_folder, recursive, protect))
            .collect();

        for outcome in results {
            let (result, subdir) = match outcome {
                EntryOutcome::Processed(result, subdir) => (result, subdir),
                EntryOutcome::Protected(path) => {
                    skipped.push(path);
                    continue;
                }
            };
            match result {
                Ok(Some(c)) => converted.push(c),
                Ok(None) => {}
                Err(e) => errors.push(e),
            }
            if recursive && let Some(d) = subdir {
                queue.push_back(d);
            }
        }
    }

    skipped.sort();
    Ok(DirectoryResult {
        converted,
        errors,
        skipped,
    })
}

/// Check if two paths are on the same filesystem.
fn is_same_filesystem(original_path: &Path, new_path: &Path) -> bool {
    let original_dev = fs::metadata(original_path).map(|m| m.dev()).unwrap_or(0);
    let new_dev = fs::metadata(new_path).map(|m| m.dev()).unwrap_or(0);
    original_dev == new_dev
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use tempfile::TempDir;

    /// Create a file with NFD filename in the given directory.
    fn create_nfd_file(dir: &Path, name: &str) -> PathBuf {
        let nfd_name: String = name.nfd().collect();
        let path = dir.join(&nfd_name);
        File::create(&path).unwrap();
        path
    }

    #[test]
    fn volume_of_temp_dir_is_normal() {
        let temp = TempDir::new().unwrap();
        let dir = fs::canonicalize(temp.path()).unwrap();
        let dev = fs::metadata(&dir).unwrap().dev();
        let volume = volume_of(dev, &dir).expect("statfs works");
        assert_eq!(volume.key.fstype, "apfs");
        assert!(volume.local);
        assert_eq!(volume_kind(&volume, &dir), VolumeKind::Normal);
    }

    #[test]
    fn name_mode_parent_component_renames_that_folder() {
        let temp = TempDir::new().unwrap();
        let nfd_dir = temp.path().join("폴더".nfd().collect::<String>());
        fs::create_dir(&nfd_dir).unwrap();
        let sub = nfd_dir.join("sub");
        fs::create_dir(&sub).unwrap();
        let result = normalize_single_file(&sub.join(".."), NormalizationTarget::NFC)
            .unwrap()
            .expect("renamed");
        assert_eq!(result.to.file_name().unwrap(), "폴더");
        let names: Vec<String> = fs::read_dir(temp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["폴더".to_string()]);
    }

    /// Manual check on other file systems: set `NFD2NFC_VOLUME_DIRS` to writable
    /// folders on mounted volumes (colon separated) and run with `--ignored`.
    #[test]
    #[ignore]
    fn rename_on_other_volumes() {
        let Ok(dirs) = std::env::var("NFD2NFC_VOLUME_DIRS") else {
            return;
        };
        for dir in dirs.split(':').map(PathBuf::from) {
            for (kind, is_dir) in [("file", false), ("folder", true)] {
                let name = format!("볼륨{kind}");
                let nfd_name: String = name.nfd().collect();
                let path = dir.join(&nfd_name);
                let clean = || {
                    for p in [dir.join(&name), path.clone()] {
                        let _ = fs::remove_dir(&p).or_else(|_| fs::remove_file(&p));
                    }
                };
                clean();
                if is_dir {
                    fs::create_dir(&path).unwrap();
                } else {
                    File::create(&path).unwrap();
                }
                let outcome = rename_checked(&path, &name);
                let stored = get_actual_file_name(&dir.join(&name)).unwrap();
                let listed = fs::read_dir(&dir)
                    .unwrap()
                    .filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .find(|n| n.nfc().collect::<String>() == name)
                    .unwrap();
                println!(
                    "{} {kind}: {:?}, getattrlist NFC: {}, readdir NFC: {}",
                    dir.display(),
                    outcome,
                    is_nfc(&stored),
                    is_nfc(&listed)
                );
                clean();
            }
        }
    }

    #[test]
    fn test_get_actual_file_name_returns_nfd() {
        let temp = TempDir::new().unwrap();
        let nfd_name: String = "카페.txt".nfd().collect();
        let path = temp.path().join(&nfd_name);
        File::create(&path).unwrap();

        let actual = get_actual_file_name(&path).unwrap();
        assert!(!is_nfc(&actual), "Should return NFD name from disk");
        assert_eq!(actual, nfd_name);
    }

    #[test]
    fn actual_name_of_symlink_and_fifo() {
        let temp = TempDir::new().unwrap();
        let target = temp.path().join("target.txt");
        File::create(&target).unwrap();
        let link_name: String = "링크".nfd().collect();
        let link = temp.path().join(&link_name);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        // The link's own name, not its target's.
        assert_eq!(get_actual_file_name(&link).unwrap(), link_name);

        let fifo_name: String = "파이프".nfd().collect();
        let fifo = temp.path().join(&fifo_name);
        let c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        // Returns without blocking.
        assert_eq!(get_actual_file_name(&fifo).unwrap(), fifo_name);

        let missing = get_actual_file_name(&temp.path().join("missing")).unwrap_err();
        assert!(missing.is_not_found());
    }

    #[test]
    fn rename_checked_converts_and_reports_gone() {
        let temp = TempDir::new().unwrap();
        let path = create_nfd_file(temp.path(), "카페.txt");
        let nfc = NormalizationTarget::NFC.convert(&path.file_name().unwrap().to_string_lossy());
        match rename_checked(&path, &nfc) {
            RenameOutcome::Renamed(new) => assert_eq!(new, temp.path().join(&nfc)),
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(
            rename_checked(&temp.path().join("missing"), "x"),
            RenameOutcome::Gone
        ));
        // A different item with the target name is never overwritten.
        File::create(temp.path().join("a")).unwrap();
        File::create(temp.path().join("b")).unwrap();
        assert!(matches!(
            rename_checked(&temp.path().join("a"), "b"),
            RenameOutcome::Skipped(SkipReason::TargetExists)
        ));
    }

    #[test]
    fn test_normalize_single_file_converts_to_nfc() {
        let temp = TempDir::new().unwrap();
        let path = create_nfd_file(temp.path(), "테스트.txt");

        normalize_single_file(&path, NormalizationTarget::NFC).unwrap();

        let entries: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert_eq!(entries.len(), 1);

        let name = entries[0].file_name().to_string_lossy().to_string();
        assert!(is_nfc(&name), "File should be NFC after conversion");
    }

    #[test]
    fn test_normalize_directory_recursive() {
        let temp = TempDir::new().unwrap();

        // Create nested structure with NFD names
        let sub = temp.path().join("서브폴더".nfd().collect::<String>());
        fs::create_dir(&sub).unwrap();
        create_nfd_file(temp.path(), "파일1.txt");
        create_nfd_file(&sub, "파일2.txt");

        normalize_directory(
            temp.path(),
            true,
            NormalizationTarget::NFC,
            &ProtectRules::empty(),
        )
        .unwrap();

        // Verify all entries are NFC
        fn check_all_nfc(dir: &Path) -> bool {
            for entry in fs::read_dir(dir).unwrap().filter_map(|e| e.ok()) {
                let name = entry.file_name().to_string_lossy().to_string();
                if !is_nfc(&name) {
                    return false;
                }
                if entry.path().is_dir() && !check_all_nfc(&entry.path()) {
                    return false;
                }
            }
            true
        }

        assert!(check_all_nfc(temp.path()));
    }

    #[test]
    fn test_no_conversion_needed() {
        let temp = TempDir::new().unwrap();
        let nfc_name = "already_nfc.txt";
        let path = temp.path().join(nfc_name);
        File::create(&path).unwrap();

        // Should succeed without error
        normalize_single_file(&path, NormalizationTarget::NFC).unwrap();

        // File should still exist with same name
        assert!(path.exists());
    }

    fn protect_rules(patterns: &[&str]) -> ProtectRules {
        let ps: Vec<crate::protect::ProtectPattern> = patterns
            .iter()
            .map(|p| crate::protect::ProtectPattern::new(p))
            .collect();
        ProtectRules::new(&ps)
    }

    /// Build: root/Foo.app/한글.txt, root/.hidden/한글, root/일반/한글.txt (all NFD).
    fn build_protect_tree(root: &Path) {
        let app = root.join("Foo.app");
        fs::create_dir(&app).unwrap();
        create_nfd_file(&app, "한글.txt");
        let hidden = root.join(".hidden");
        fs::create_dir(&hidden).unwrap();
        create_nfd_file(&hidden, "한글");
        let normal = root.join("일반".nfd().collect::<String>());
        fs::create_dir(&normal).unwrap();
        create_nfd_file(&normal, "한글.txt");
    }

    fn nfd_names_under(dir: &Path) -> usize {
        let mut count = 0;
        for entry in fs::read_dir(dir).unwrap().filter_map(|e| e.ok()) {
            if !is_nfc(&entry.file_name().to_string_lossy()) {
                count += 1;
            }
            if entry.path().is_dir() {
                count += nfd_names_under(&entry.path());
            }
        }
        count
    }

    #[test]
    fn test_normalize_directory_skips_protected() {
        let temp = TempDir::new().unwrap();
        build_protect_tree(temp.path());

        let rules = protect_rules(&["*.app", ".*"]);
        let result =
            normalize_directory(temp.path(), true, NormalizationTarget::NFC, &rules).unwrap();

        // 일반 folder and its file converted; protected items untouched.
        assert_eq!(result.converted.len(), 2);
        assert_eq!(result.skipped.len(), 2);
        assert_eq!(nfd_names_under(temp.path()), 2);
        assert!(result.skipped.iter().any(|p| p.ends_with("Foo.app")));
        assert!(result.skipped.iter().any(|p| p.ends_with(".hidden")));
    }

    #[test]
    fn test_normalize_directory_without_protection() {
        let temp = TempDir::new().unwrap();
        build_protect_tree(temp.path());

        let result = normalize_directory(
            temp.path(),
            true,
            NormalizationTarget::NFC,
            &ProtectRules::empty(),
        )
        .unwrap();
        assert!(result.skipped.is_empty());
        assert_eq!(nfd_names_under(temp.path()), 0);
    }

    #[test]
    fn test_path_pattern_applies_to_relative_root() {
        let temp = TempDir::new().unwrap();
        let canonical = fs::canonicalize(temp.path()).unwrap();
        let keep = canonical.join("keep");
        fs::create_dir(&keep).unwrap();
        create_nfd_file(&keep, "한글.txt");

        let pattern = keep.to_string_lossy().to_string();
        let rules = protect_rules(&[pattern.as_str()]);

        // Walk via a non-canonical path (`<tmp>/keep/..`) to mimic relative/symlinked targets.
        let indirect = temp.path().join("keep").join("..");
        let result =
            normalize_directory(&indirect, true, NormalizationTarget::NFC, &rules).unwrap();
        assert_eq!(result.skipped.len(), 1);
        assert_eq!(nfd_names_under(&keep), 1);
    }
}
