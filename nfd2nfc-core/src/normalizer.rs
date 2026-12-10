use crate::dirread::{DirItem, DirRead, is_gone, read_dir_checked};
use crate::protect::{ProtectRules, TargetScope};
use log::warn;
use rayon::prelude::*;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, LazyLock, Mutex};
use thiserror::Error;
use unicode_normalization::{IsNormalized, UnicodeNormalization, is_nfc, is_nfc_quick, is_nfd};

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

/// Whether normalization changes `c` on its own (Unicode `NFC_Quick_Check=No`: the
/// characters no NFC or NFD text contains). These are CJK compatibility ideographs
/// (U+FA19 → U+795E), signs such as U+212B, U+2126 and U+2000, and composition
/// exclusions. A conversion never changes them: no decomposition produces them, so
/// a name that has them was written that way, and replacing them changes the
/// character (a compatibility ideograph's glyph, for instance). How macOS treats
/// them depends on the path a name takes (measured on macOS 27): Finder replaces
/// them when a name is entered (pasted, at least), POSIX calls keep a name as
/// given, and FileManager keeps those in U+2000–U+2FFF, U+F900–U+FAFF and
/// U+2F800–U+2FAFF and replaces the others.
fn changed_alone(c: char) -> bool {
    !c.is_ascii() && is_nfc_quick(std::iter::once(c)) == IsNormalized::No
}

/// `name` with every run between characters that are `changed_alone` put in
/// `target`'s form, those characters left as they are. Since no NFC or NFD text
/// contains them, a name without them converts as in plain NFC or NFD.
fn convert_runs(name: &str, target: NormalizationTarget) -> String {
    fn push_run(out: &mut String, run: &str, target: NormalizationTarget) {
        match target {
            NormalizationTarget::NFC => out.extend(run.nfc()),
            NormalizationTarget::NFD => out.extend(run.nfd()),
        }
    }
    let mut out = String::with_capacity(name.len());
    let mut start = 0;
    for (i, c) in name.char_indices() {
        if changed_alone(c) {
            push_run(&mut out, &name[start..i], target);
            out.push(c);
            start = i + c.len_utf8();
        }
    }
    push_run(&mut out, &name[start..], target);
    out
}

impl NormalizationTarget {
    /// Whether `name` is in plain NFC or NFD (this form). Such text has no
    /// `changed_alone` character, so `convert` leaves it as it is. Far cheaper than
    /// converting, and true for most names.
    fn is_plain(&self, name: &str) -> bool {
        name.is_ascii()
            || match self {
                NormalizationTarget::NFC => is_nfc(name),
                NormalizationTarget::NFD => is_nfd(name),
            }
    }

    /// `name` in this form: its decomposed parts composed (NFC) or its composed
    /// parts decomposed (NFD). Characters that normalization changes on their own
    /// (`changed_alone`: CJK compatibility ideographs and the like) stay as they are.
    pub fn convert(&self, name: &str) -> String {
        if self.is_plain(name) {
            return name.to_string();
        }
        convert_runs(name, *self)
    }

    /// Whether `convert` changes `name`.
    pub fn needs_conversion(&self, name: &str) -> bool {
        if self.is_plain(name) {
            return false;
        }
        // Without such characters `convert` is plain normalization, which changes it.
        if !name.chars().any(changed_alone) {
            return true;
        }
        self.convert(name) != name
    }
}

/// `text` with its decomposed parts composed: `NormalizationTarget::NFC.convert`.
/// For display: decomposed text shows composed, and no character turns into another.
pub fn compose(text: &str) -> String {
    NormalizationTarget::NFC.convert(text)
}

/// Whether `text` has no decomposed part to compose (`compose` leaves it as it is).
pub fn is_composed(text: &str) -> bool {
    !NormalizationTarget::NFC.needs_conversion(text)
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

    #[error("Not a directory: '{0}'")]
    NotADirectory(String),

    #[error("Failed to look up '{0}': {1}")]
    LookupError(String, std::io::Error),

    #[error("Name is not valid UTF-8")]
    Utf8Error,

    #[error("Not renamed '{0}': {1}")]
    NotRenamed(String, SkipReason),

    /// The target of a manual conversion is protected (see `ProtectRules::protecting`).
    #[error("'{path}' is {} \"{pattern}\"", protected_by(*inside))]
    Protected {
        path: String,
        pattern: String,
        inside: bool,
    },
}

/// How a protected target relates to the pattern: "protected by", or "inside a
/// location protected by" when the pattern matches a folder the target lies in.
pub fn protected_by(inside: bool) -> &'static str {
    if inside {
        "inside a location protected by"
    } else {
        "protected by"
    }
}

impl NormalizerError {
    /// The item is not there (any more): missing, or a folder on the way is no
    /// longer a folder.
    pub fn is_gone(&self) -> bool {
        matches!(self, NormalizerError::LookupError(_, e) if is_gone(e))
    }

    /// The error without the paths it names, for reports that show the path
    /// already (like the item errors of a folder conversion).
    pub fn without_path(&self) -> String {
        match self {
            NormalizerError::NotRenamed(_, reason) => reason.to_string(),
            NormalizerError::RenameError { source: e, .. }
            | NormalizerError::ReadDirError(_, e)
            | NormalizerError::LookupError(_, e) => e.to_string(),
            NormalizerError::InvalidName(_) => "Invalid file/folder name".to_string(),
            NormalizerError::NotADirectory(_) => "Not a directory".to_string(),
            NormalizerError::Utf8Error => self.to_string(),
            NormalizerError::Protected {
                pattern, inside, ..
            } => {
                let mut text = protected_by(*inside).to_string();
                text[..1].make_ascii_uppercase();
                format!("{text} \"{pattern}\"")
            }
        }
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
    /// Folders whose contents are not downloaded (iCloud); left unread so they stay
    /// that way.
    pub not_downloaded: Vec<PathBuf>,
}

/// Get the actual file name as stored on disk.
///
/// Filesystem events may report a name in a different Unicode normalization form
/// than the one stored on disk. This reads the stored name with `getattrlist`
/// without following symlinks and without opening the item, so a symlink keeps its
/// own name, a FIFO cannot block, and a cloud placeholder is not downloaded.
pub fn get_actual_file_name(path: &Path) -> Result<String, NormalizerError> {
    get_actual_file_name_os(path)?
        .into_string()
        .map_err(|_| NormalizerError::Utf8Error)
}

/// [`get_actual_file_name`] for any name, including one that is not valid UTF-8.
pub fn get_actual_file_name_os(path: &Path) -> Result<OsString, NormalizerError> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| NormalizerError::InvalidName(path.display().to_string()))?;

    // SAFETY: attrlist is a plain C struct; all-zero is a valid empty request.
    let mut request: libc::attrlist = unsafe { std::mem::zeroed() };
    request.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
    request.commonattr = libc::ATTR_CMN_NAME;

    // u32 total length + attrreference_t + the name + NUL. A name is at most 255
    // UTF-16 units on HFS+ and APFS, up to 765 UTF-8 bytes (more than NAME_MAX, 255
    // bytes), so there is room to spare.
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
        return Err(NormalizerError::LookupError(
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
    Ok(OsStr::from_bytes(name.to_bytes()).to_os_string())
}

/// The folder holding `path`, or `.` for a bare name.
fn parent_or_dot(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

/// Whether `path` names a folder by where it leads rather than by a name of its own:
/// `/`, `.`, `..`, or ending in `/..`, `/` or `/.`. `Path` drops a trailing `/` and
/// `/.` (`file_name` of `link/` is `link`), while the kernel follows a symlink there.
pub(crate) fn leads_to_folder(path: &Path) -> bool {
    let bytes = path.as_os_str().as_bytes();
    path.file_name().is_none() || bytes.ends_with(b"/") || bytes.ends_with(b"/.")
}

/// `path` as stored on disk: its folder resolved through symlinks (firmlink form)
/// and its own name as the volume keeps it (a symlink at the end is not followed).
/// A path that names no item of its own (see `leads_to_folder`) is the folder it
/// leads to, through a symlink too; `/` stays `/`.
pub fn stored_path(path: &Path) -> Result<PathBuf, NormalizerError> {
    let lookup = |e| NormalizerError::LookupError(path.display().to_string(), e);
    if leads_to_folder(path) {
        // Firmlink form like every other result; canonical, so no symlink and a
        // name of its own, unless it is `/`.
        let real = crate::utils::prefer_firmlink_path(fs::canonicalize(path).map_err(lookup)?);
        if real.file_name().is_none() {
            return Ok(real);
        }
        return stored_path(&real);
    }
    let name = get_actual_file_name_os(path)?;
    let parent = fs::canonicalize(parent_or_dot(path)).map_err(lookup)?;
    Ok(crate::utils::prefer_firmlink_path(parent).join(name))
}

/// Whether `source` (an item in `dir`, not followed) is on another device than the
/// folder holding it: another volume is mounted there.
fn is_mount_point(dir: &Path, source: &fs::Metadata) -> bool {
    fs::metadata(dir).is_ok_and(|d| d.dev() != source.dev())
}

/// Why a rename was not done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// A different item, or another hard link of the same file, already has the
    /// converted name (normalization-sensitive volume).
    TargetExists,
    /// HFS+ always stores names decomposed, so the rename would change nothing.
    Hfs,
    /// Case-sensitive APFS keeps a name in the form it was created in: renaming it to
    /// another Unicode form of the same name changes nothing.
    CaseSensitive,
    /// The volume shows the old form of the name: exFAT, FAT and UDF show names
    /// decomposed on macOS whatever is stored, and other local volumes are found out
    /// when a rename reports success but the old name stays.
    NotKept,
    /// The item is the folder another volume is mounted on: its name belongs to the
    /// mount, and the kernel refuses to rename it.
    MountPoint,
}

impl std::fmt::Display for SkipReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            SkipReason::TargetExists => {
                "another item, or another hard link of this file, already has the converted name"
            }
            SkipReason::Hfs => "HFS+ volumes always store names decomposed",
            SkipReason::CaseSensitive => {
                "case-sensitive APFS volumes keep names in the form they were created in"
            }
            SkipReason::NotKept => "the volume does not keep a name changed between NFC and NFD",
            SkipReason::MountPoint => {
                "the item is a mount point (its name belongs to the volume mounted there)"
            }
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

impl RenameOutcome {
    /// The new path, or the error for an item at `path` that was not renamed to
    /// `new_name`.
    fn into_result(self, path: &Path, new_name: &str) -> Result<PathBuf, NormalizerError> {
        match self {
            RenameOutcome::Renamed(new_path) => Ok(new_path),
            RenameOutcome::Skipped(reason) => Err(NormalizerError::NotRenamed(
                path.display().to_string(),
                reason,
            )),
            RenameOutcome::Gone => Err(NormalizerError::LookupError(
                path.display().to_string(),
                std::io::Error::from_raw_os_error(libc::ENOENT),
            )),
            RenameOutcome::Failed(e) => Err(NormalizerError::RenameError {
                from: path.display().to_string(),
                to: path.with_file_name(new_name).display().to_string(),
                source: e,
            }),
        }
    }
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
    /// The volume shows the old name form whatever is stored (exFAT, FAT, UDF).
    /// Other volumes are learned per direction (see `learn_not_kept`).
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
static VOLUMES: LazyLock<Mutex<HashMap<VolumeKey, VolumeKind>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// A mounted volume, as the rename checks need it.
struct Volume {
    key: VolumeKey,
    /// Mounted from this computer (not over the network).
    local: bool,
}

/// The volume holding `dir` (on device `dev`), or `None` if it cannot be told.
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
    let mount = crate::utils::abbreviate_home_path(&volume.mount);
    let fstype = &volume.fstype;
    match kind {
        VolumeKind::Normal => {}
        VolumeKind::Hfs => warn!(
            "{mount} ({fstype}) is an HFS+ volume, which always stores names decomposed; \
             names on this volume are not converted"
        ),
        VolumeKind::CaseSensitive => warn!(
            "{mount} ({fstype}) is a case-sensitive APFS volume, which keeps names in the \
             form they were created in; names on this volume are not converted"
        ),
        VolumeKind::NotKept => warn!(
            "{mount} ({fstype}) does not keep a name changed between NFC and NFD, so names \
             on it are left as they are"
        ),
    }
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
        (None, None) => match volume.key.fstype.as_str() {
            "hfs" => VolumeKind::Hfs,
            "exfat" | "msdos" | "udf" => VolumeKind::NotKept,
            _ => VolumeKind::Normal,
        },
    };
    if cached != Some(kind) {
        warn_volume(&volume.key, kind);
        cache.insert(volume.key.clone(), kind);
    }
    kind
}

/// A volume and a rename direction (`true`: to a composed name, `is_composed`).
type RenameKey = (VolumeKey, bool);

/// What renames on volumes other than APFS were seen to do, per direction: `true`
/// when the new name was kept (the directory listing is not read again after each
/// rename that way), `false` when the old name stayed (such renames are not done).
static RENAMES_SEEN: LazyLock<Mutex<HashMap<RenameKey, bool>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn seen_kept(key: &RenameKey) -> Option<bool> {
    RENAMES_SEEN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(key)
        .copied()
}

fn mark_verified(key: RenameKey) {
    RENAMES_SEEN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, true);
}

/// Remember that `volume` keeps the old name for renames in this direction. Only
/// for local volumes other than APFS: on APFS a mismatch means someone else renamed
/// the item in between, and over the network it may be a stale client cache.
fn learn_not_kept(volume: &Volume, key: RenameKey) {
    if !volume.local || volume.key.fstype == "apfs" {
        return;
    }
    let nfc = key.1;
    let before = RENAMES_SEEN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, false);
    if before != Some(false) {
        let mount = crate::utils::abbreviate_home_path(&volume.key.mount);
        let form = if nfc { "NFC" } else { "NFD" };
        warn!(
            "{mount} ({}) does not keep a name changed to {form}, so such names on it are \
             left as they are",
            volume.key.fstype
        );
    }
}

/// Network volumes that did not keep renames in one direction, remembered only
/// within one folder conversion. A mismatch over the network may come from a stale
/// client cache, so it is never remembered for good (and the watcher checks every
/// rename), but a folder conversion should not read the folder again for each item:
/// after two such renames in a row the rest of that conversion skips them.
#[derive(Default)]
struct NotKeptMemo(Mutex<HashMap<RenameKey, u8>>);

impl NotKeptMemo {
    /// How many renames in a row are needed before the rest are skipped.
    const IN_A_ROW: u8 = 2;

    fn known(&self, key: &RenameKey) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .is_some_and(|&n| n >= Self::IN_A_ROW)
    }

    fn record(&self, key: &RenameKey, kept: bool) {
        let mut streaks = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if kept {
            streaks.remove(key);
        } else {
            let n = streaks.entry(key.clone()).or_default();
            *n = n.saturating_add(1);
        }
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
/// report success without changing it: always on APFS (cheap), and elsewhere until
/// a rename in the same direction (to NFC or to NFD) is seen to stick on that volume.
///
/// On APFS, names that differ only in Unicode normalization refer to the same item.
/// On case-insensitive APFS the kernel's exclusive rename lets the item take another
/// form of its name; case-sensitive APFS keeps the form a name was created in, so it
/// is skipped (`SkipReason::CaseSensitive`).
///
/// No symlink in `path` is followed (macOS 11 and later): callers pass the path an
/// item was found at, and a folder on the way that has since been replaced by a
/// symlink must not lead the rename somewhere else. Such a path counts as gone.
pub fn rename_checked(path: &Path, new_name: &str) -> RenameOutcome {
    rename_checked_in(path, new_name, None)
}

/// [`rename_checked`] within a folder conversion, which remembers network volumes
/// that do not keep renames in `not_kept`.
fn rename_checked_in(path: &Path, new_name: &str, not_kept: Option<&NotKeptMemo>) -> RenameOutcome {
    let Some(old_name) = path.file_name() else {
        return RenameOutcome::Gone;
    };
    let new_path = path.with_file_name(new_name);
    let dir = parent_or_dot(path);
    let source = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if is_gone(&e) => return RenameOutcome::Gone,
        Err(e) => return RenameOutcome::Failed(e),
    };
    if is_mount_point(dir, &source) {
        return RenameOutcome::Skipped(SkipReason::MountPoint);
    }
    let volume = volume_of(source.dev(), dir);
    if let Some(reason) = volume
        .as_ref()
        .and_then(|v| volume_kind(v, dir).skip_reason())
    {
        return RenameOutcome::Skipped(reason);
    }
    let apfs = volume.as_ref().is_some_and(|v| v.key.fstype == "apfs");
    let key = volume
        .as_ref()
        .map(|v| (v.key.clone(), is_composed(new_name)));
    let seen = if apfs {
        None
    } else {
        key.as_ref().and_then(seen_kept)
    };
    if seen == Some(false) {
        return RenameOutcome::Skipped(SkipReason::NotKept);
    }
    // The memo of this conversion, for network volumes (`learn_not_kept` keeps local ones).
    let memo = not_kept
        .zip(key.as_ref())
        .filter(|_| volume.as_ref().is_some_and(|v| !v.local && !apfs));
    if memo.is_some_and(|(m, key)| m.known(key)) {
        return RenameOutcome::Skipped(SkipReason::NotKept);
    }
    let verified = seen == Some(true);
    match rename_no_replace(path, &new_path, &source, apfs) {
        Ok(()) => {}
        Err(Refused::TargetExists) => return RenameOutcome::Skipped(SkipReason::TargetExists),
        Err(Refused::Io(e)) if is_gone(&e) => return RenameOutcome::Gone,
        Err(Refused::Io(e)) => return RenameOutcome::Failed(e),
    }
    // Other volumes are checked until one rename in this direction is seen to stick.
    if !verified {
        match name_kept(dir, old_name, new_name, apfs) {
            Some(false) => {
                if let Some((m, key)) = memo {
                    m.record(key, false);
                }
                if let (Some(v), Some(key)) = (&volume, key) {
                    learn_not_kept(v, key);
                }
                return RenameOutcome::Skipped(SkipReason::NotKept);
            }
            Some(true) if !apfs => {
                if let Some((m, key)) = memo {
                    m.record(key, true);
                }
                if let Some(key) = key {
                    mark_verified(key);
                }
            }
            _ => {}
        }
    }
    RenameOutcome::Renamed(new_path)
}

/// What [`rename_checked`] would do, without renaming (dry runs): the item is
/// looked up, then the volume and a different item that has the new name are
/// checked; a new name that cannot be looked up fails, as the rename would. A volume
/// that keeps the old name is known only once a rename in the same direction shows
/// it, unless its file system type tells.
fn predict_rename(dir: &Path, path: &Path, new_name: &str) -> RenameOutcome {
    let source = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if is_gone(&e) => return RenameOutcome::Gone,
        Err(e) => return RenameOutcome::Failed(e),
    };
    if is_mount_point(dir, &source) {
        return RenameOutcome::Skipped(SkipReason::MountPoint);
    }
    let volume = volume_of(source.dev(), dir);
    let apfs = volume.as_ref().is_some_and(|v| v.key.fstype == "apfs");
    if let Some(volume) = &volume {
        if let Some(reason) = volume_kind(volume, dir).skip_reason() {
            return RenameOutcome::Skipped(reason);
        }
        let key = (volume.key.clone(), is_composed(new_name));
        if !apfs && seen_kept(&key) == Some(false) {
            return RenameOutcome::Skipped(SkipReason::NotKept);
        }
    }
    let new_path = dir.join(new_name);
    match name_holder(fs::symlink_metadata(&new_path)) {
        Ok(Some(t))
            if !same_item(&t, &source) || other_link_named(path, &new_path, &source, apfs) =>
        {
            RenameOutcome::Skipped(SkipReason::TargetExists)
        }
        Ok(_) => RenameOutcome::Renamed(new_path),
        Err(e) if is_gone(&e) => RenameOutcome::Gone,
        Err(e) => RenameOutcome::Failed(e),
    }
}

enum Refused {
    /// A different item has the new name.
    TargetExists,
    Io(std::io::Error),
}

/// `renamex_np` flag: fail if a symlink is met anywhere while resolving either
/// path (the items themselves may be symlinks). Not in the `libc` crate.
const RENAME_NOFOLLOW_ANY: libc::c_uint = 0x0000_0010;

/// `renamex_np` without following symlinks in the paths. Where that flag is not known
/// (`EINVAL` before macOS 11), a call without other `flags` falls back to a plain
/// rename; with other flags the error is returned, and `rename_no_replace` then
/// checks the target itself.
fn rename_nofollow(from: &CStr, to: &CStr, flags: libc::c_uint) -> std::io::Result<()> {
    // SAFETY: both are valid C strings.
    let rc = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), flags | RENAME_NOFOLLOW_ANY) };
    if rc == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EINVAL) && flags == 0 {
        // SAFETY: as above.
        if unsafe { libc::rename(from.as_ptr(), to.as_ptr()) } == 0 {
            return Ok(());
        }
        return Err(std::io::Error::last_os_error());
    }
    Err(err)
}

/// Rename `from` to `to` without replacing a different item and without following
/// symlinks in the paths. The kernel refuses atomically with `RENAME_EXCL`; where
/// a file system or OS does not support it, the target is checked first (a small
/// window remains there).
fn rename_no_replace(
    from: &Path,
    to: &Path,
    source: &fs::Metadata,
    apfs: bool,
) -> Result<(), Refused> {
    let (Ok(c_from), Ok(c_to)) = (
        CString::new(from.as_os_str().as_bytes()),
        CString::new(to.as_os_str().as_bytes()),
    ) else {
        return Err(Refused::Io(std::io::ErrorKind::InvalidInput.into()));
    };
    let err = match rename_nofollow(&c_from, &c_to, libc::RENAME_EXCL) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    match err.raw_os_error() {
        Some(libc::EEXIST) => match fs::symlink_metadata(to) {
            // `t` is read now: its link count may have changed since `source` was.
            Ok(t) if same_item(&t, source) => {
                rename_onto_itself(from, to, &t, apfs, &c_from, &c_to)
            }
            _ => Err(Refused::TargetExists),
        },
        Some(libc::ENOTSUP | libc::EINVAL) => {
            rename_after_check(from, to, source, apfs, &c_from, &c_to)
        }
        _ => Err(Refused::Io(err)),
    }
}

fn same_item(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

/// Whether `to` is another hard link of `source` beside `from` (`from` is the name
/// the item is stored under). Only a file with more than one link is looked at
/// (folders cannot be hard links here), so the common case costs nothing. APFS
/// compares names loosely, so two links there differ by more than their form: the
/// stored name of `to` being exactly `to`'s name tells it. Elsewhere (exFAT/FAT echo
/// the looked-up name) both names must be listed, byte for byte, in their folder.
fn other_link_named(from: &Path, to: &Path, source: &fs::Metadata, apfs: bool) -> bool {
    if source.file_type().is_dir() || source.nlink() < 2 {
        return false;
    }
    let (Some(old), Some(new)) = (from.file_name(), to.file_name()) else {
        return false;
    };
    if apfs {
        return get_actual_file_name_os(to).is_ok_and(|n| n == new);
    }
    let Ok(entries) = fs::read_dir(parent_or_dot(from)) else {
        return false;
    };
    let (mut old_seen, mut new_seen) = (false, false);
    for name in entries.flatten().map(|e| e.file_name()) {
        old_seen |= name == old;
        new_seen |= name == new;
        if old_seen && new_seen {
            return true;
        }
    }
    false
}

/// The new name finds the item itself. Either the volume compares names loosely
/// (one directory entry: a plain rename changes the form of its name), or the new
/// name is another hard link of the same file (two entries: rename(2) would do
/// nothing and still succeed), which is refused like any other taken name.
fn rename_onto_itself(
    from: &Path,
    to: &Path,
    source: &fs::Metadata,
    apfs: bool,
    c_from: &CStr,
    c_to: &CStr,
) -> Result<(), Refused> {
    if other_link_named(from, to, source, apfs) {
        return Err(Refused::TargetExists);
    }
    rename_nofollow(c_from, c_to, 0).map_err(Refused::Io)
}

/// Devices on which a `rename_after_check` is between its check and its rename, so
/// that two renames in this process (a folder conversion's parallel items, the
/// watcher's concurrent events and its scan) cannot both find a new name free and the
/// second replace the first. Per device, so a stalled network volume does not hold up
/// renames elsewhere. Other processes are not covered.
static CHECKED_RENAMES: Mutex<BTreeSet<u64>> = Mutex::new(BTreeSet::new());
static CHECKED_RENAME_DONE: Condvar = Condvar::new();

/// The turn of one device in `CHECKED_RENAMES`, given back on drop.
struct DeviceTurn(u64);

impl DeviceTurn {
    fn wait_for(dev: u64) -> Self {
        let mut busy = CHECKED_RENAMES.lock().unwrap_or_else(|e| e.into_inner());
        while !busy.insert(dev) {
            busy = CHECKED_RENAME_DONE
                .wait(busy)
                .unwrap_or_else(|e| e.into_inner());
        }
        DeviceTurn(dev)
    }
}

impl Drop for DeviceTurn {
    fn drop(&mut self) {
        CHECKED_RENAMES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
        CHECKED_RENAME_DONE.notify_all();
    }
}

/// The item that has a name, from its lookup: `None` only when nothing has it. Any
/// other lookup error leaves the name unknown, so it is not free.
fn name_holder(lookup: std::io::Result<fs::Metadata>) -> std::io::Result<Option<fs::Metadata>> {
    match lookup {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Where the kernel cannot refuse an existing target itself: check it, then rename,
/// one at a time per device in this process (other processes can still race it).
/// Only a missing name counts as free: any other lookup error refuses the rename (an
/// error showing the item is gone is reported as gone by the caller).
fn rename_after_check(
    from: &Path,
    to: &Path,
    source: &fs::Metadata,
    apfs: bool,
    c_from: &CStr,
    c_to: &CStr,
) -> Result<(), Refused> {
    let _turn = DeviceTurn::wait_for(source.dev());
    match name_holder(fs::symlink_metadata(to)).map_err(Refused::Io)? {
        Some(t) if same_item(&t, source) => rename_onto_itself(from, to, &t, apfs, c_from, c_to),
        Some(_) => Err(Refused::TargetExists),
        None => rename_nofollow(c_from, c_to, 0).map_err(Refused::Io),
    }
}

/// The item a manual conversion works on, as its protection is judged: for a
/// folder conversion (`folder`) the folder `path` leads to, canonical in firmlink
/// form; for a name conversion the item `stored_path` finds.
pub fn conversion_target(path: &Path, folder: bool) -> Result<PathBuf, NormalizerError> {
    if folder {
        fs::canonicalize(path)
            .map(crate::utils::prefer_firmlink_path)
            .map_err(|e| NormalizerError::ReadDirError(path.display().to_string(), e))
    } else {
        stored_path(path)
    }
}

/// The error refusing a conversion of `target` (shown as `path`, worked on with
/// `scope`) that `protect` protects.
fn refuse_protected(
    protect: &ProtectRules,
    target: &Path,
    scope: TargetScope,
    path: &Path,
) -> Result<(), NormalizerError> {
    match protect.protecting(target, scope) {
        Some(p) => Err(NormalizerError::Protected {
            path: path.display().to_string(),
            pattern: p.pattern.to_string(),
            inside: p.inside,
        }),
        None => Ok(()),
    }
}

/// Normalize a single file/folder name to the target normalization form.
///
/// The item is found with [`stored_path`] (its folder resolved, its own name as
/// stored, a symlink at the end not followed), then renamed with [`rename_checked`]
/// if its name needs conversion. An item that `protect` protects is refused
/// (`Protected`), whether or not its name needs conversion; pass
/// `ProtectRules::empty()` to convert it anyway.
pub fn normalize_single_file(
    target_path: &Path,
    target: NormalizationTarget,
    protect: &ProtectRules,
) -> Result<Option<ConversionResult>, NormalizerError> {
    single_file(target_path, target, protect, false)
}

/// What [`normalize_single_file`] would do, without renaming: the same result,
/// including the skips that can be told beforehand (see `predict_rename`).
pub fn preview_single_file(
    target_path: &Path,
    target: NormalizationTarget,
    protect: &ProtectRules,
) -> Result<Option<ConversionResult>, NormalizerError> {
    single_file(target_path, target, protect, true)
}

fn single_file(
    target_path: &Path,
    target: NormalizationTarget,
    protect: &ProtectRules,
    dry_run: bool,
) -> Result<Option<ConversionResult>, NormalizerError> {
    // `dir/..`, `.`, `link/` and `link/.` name no item of their own: `stored_path`
    // works on the folder they lead to (not on a symlink's own name). The rename
    // follows no symlink in the path, so start from the real folder.
    let actual_path = conversion_target(target_path, false)?;
    // `/` has no name of its own (getattrlist gives the startup volume's name).
    if actual_path.parent().is_none() {
        return Ok(None);
    }
    refuse_protected(protect, &actual_path, TargetScope::Name, target_path)?;
    let actual_name = actual_path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or(NormalizerError::Utf8Error)?;

    if !target.needs_conversion(actual_name) {
        return Ok(None);
    }

    let new_name = target.convert(actual_name);
    let parent = parent_or_dot(&actual_path);

    let outcome = if dry_run {
        predict_rename(parent, &actual_path, &new_name)
    } else {
        rename_checked(&actual_path, &new_name)
    };
    let to = outcome.into_result(&actual_path, &new_name)?;
    Ok(Some(ConversionResult {
        from: actual_path,
        to,
    }))
}

/// Outcome of processing a single directory entry.
enum EntryOutcome {
    /// Rename result (or nothing to do), plus a subfolder (path, inode) to walk, or
    /// why it cannot be walked.
    Processed(
        Result<Option<ConversionResult>, ConversionError>,
        Result<Option<(PathBuf, u64)>, ConversionError>,
    ),
    /// Skipped because a protect pattern matched (not renamed, not descended).
    Protected(PathBuf),
}

/// What a directory walk is asked to do.
struct Walk<'a> {
    target: NormalizationTarget,
    /// Canonical folder the conversion was started on.
    root: &'a Path,
    /// Device of `root`: other volumes mounted inside are not entered.
    device: u64,
    recursive: bool,
    protect: &'a ProtectRules,
    dry_run: bool,
    /// Network volumes seen not to keep renames during this walk (a dry run renames
    /// nothing, so it never fills it).
    not_kept: NotKeptMemo,
}

/// Items a folder walk passes over without a report: gone meanwhile, or the mount
/// point of another volume (a folder conversion never enters other volumes, so the
/// name on top of one is not its business either).
fn left_out_of_walk(outcome: &RenameOutcome) -> bool {
    matches!(
        outcome,
        RenameOutcome::Gone | RenameOutcome::Skipped(SkipReason::MountPoint)
    )
}

/// Process one item: rename it if needed and return a subfolder to walk.
fn process_entry(dir: &Path, item: &DirItem, walk: &Walk) -> EntryOutcome {
    let path = dir.join(&item.name);

    if walk.protect.check(walk.root, &path).is_some() {
        return EntryOutcome::Protected(path);
    }

    // A name that is not valid UTF-8 is never renamed (it has no normalization form).
    let original_name = item.name.to_str();

    let (result, new_path) = match original_name {
        Some(name) if walk.target.needs_conversion(name) => {
            let new_name = walk.target.convert(name);
            let outcome = if walk.dry_run {
                predict_rename(dir, &path, &new_name)
            } else {
                rename_checked_in(&path, &new_name, Some(&walk.not_kept))
            };
            if left_out_of_walk(&outcome) {
                return EntryOutcome::Processed(Ok(None), Ok(None));
            }
            match outcome.into_result(&path, &new_name) {
                Ok(renamed_path) => {
                    // A dry run walks the folder under the name it still has.
                    let walk_path = if walk.dry_run {
                        path.clone()
                    } else {
                        renamed_path.clone()
                    };
                    (
                        Ok(Some(ConversionResult {
                            from: path,
                            to: renamed_path,
                        })),
                        walk_path,
                    )
                }
                Err(e) => (
                    Err(ConversionError {
                        path: path.clone(),
                        error: e.without_path(),
                    }),
                    path,
                ),
            }
        }
        _ => (Ok(None), path),
    };

    // Walk real folders on the same volume (symlinks are not folders here).
    if !(walk.recursive && item.is_dir) {
        return EntryOutcome::Processed(result, Ok(None));
    }
    let subdir = match fs::symlink_metadata(&new_path) {
        Ok(m) if m.file_type().is_dir() && m.dev() == walk.device => Ok(Some((new_path, m.ino()))),
        Ok(_) => Ok(None),
        // Gone meanwhile: left out, like other gone items.
        Err(e) if is_gone(&e) => Ok(None),
        // Already reported for this path (its rename failed).
        Err(_) if result.is_err() => Ok(None),
        Err(e) => Err(ConversionError {
            path: new_path,
            error: e.to_string(),
        }),
    };
    EntryOutcome::Processed(result, subdir)
}

/// Normalize filenames in a directory to the target normalization form.
///
/// If `recursive` is true, subdirectories are also processed.
/// Symlinks are not followed (their own names are converted), and folders on other
/// volumes are not entered (the mount point's own name is left as it is, without an
/// error). A folder is read
/// only if it is still the one that was found (not replaced by a symlink or by
/// another folder meanwhile), and folders whose contents are not downloaded are not
/// read at all; they are reported in `not_downloaded`.
/// A target folder that `protect` protects is refused (`Protected`; see
/// `ProtectRules::protecting`). Below it, items matching `protect` are neither
/// renamed nor descended into; they are reported in `skipped`. Pass
/// `ProtectRules::empty()` to disable protection.
/// With `dry_run`, nothing is renamed: `converted` lists what would be, and `errors`
/// the items that would be skipped for their volume or an existing name, or whose
/// new name cannot be looked up.
/// Folders that cannot be read (the target folder included) or looked up are
/// reported in `errors`.
pub fn normalize_directory(
    target_folder: &Path,
    recursive: bool,
    target: NormalizationTarget,
    protect: &ProtectRules,
    dry_run: bool,
) -> Result<DirectoryResult, NormalizerError> {
    let mut converted = Vec::new();
    let mut errors = Vec::new();
    let mut skipped = Vec::new();
    let mut not_downloaded = Vec::new();

    // Walk from the canonical path so that path patterns (stored canonically) match
    // even for relative or symlinked targets.
    let read_error = |e| NormalizerError::ReadDirError(target_folder.display().to_string(), e);
    let root = conversion_target(target_folder, true)?;
    let root_meta = fs::symlink_metadata(&root).map_err(read_error)?;
    // Canonical, so never a symlink: anything but a folder has no contents to convert.
    if !root_meta.file_type().is_dir() {
        return Err(NormalizerError::NotADirectory(
            target_folder.display().to_string(),
        ));
    }
    let scope = if recursive {
        TargetScope::Recursive
    } else {
        TargetScope::TopLevel
    };
    refuse_protected(protect, &root, scope, target_folder)?;
    let walk = Walk {
        target,
        root: &root,
        device: root_meta.dev(),
        recursive,
        protect,
        dry_run,
        not_kept: NotKeptMemo::default(),
    };

    let mut queue = VecDeque::new();
    queue.push_back((root.clone(), root_meta.ino()));

    while let Some((current_dir, ino)) = queue.pop_front() {
        #[cfg(test)]
        tests::before_read(&current_dir);
        let items = match read_dir_checked(&current_dir, walk.device, ino) {
            Ok(DirRead::Items(items)) => items,
            Ok(DirRead::Dataless) => {
                not_downloaded.push(current_dir);
                continue;
            }
            // Moved, removed or replaced since it was found: not ours to read.
            Ok(DirRead::Changed) => {
                if current_dir == root {
                    return Err(read_error(std::io::Error::from(
                        std::io::ErrorKind::NotFound,
                    )));
                }
                continue;
            }
            Err(e) => {
                errors.push(ConversionError {
                    path: current_dir,
                    error: e.to_string(),
                });
                continue;
            }
        };
        let results: Vec<_> = items
            .par_iter()
            .map(|item| process_entry(&current_dir, item, &walk))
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
            match subdir {
                Ok(Some(d)) => queue.push_back(d),
                Ok(None) => {}
                Err(e) => errors.push(e),
            }
        }
    }

    skipped.sort();
    not_downloaded.sort();
    Ok(DirectoryResult {
        converted,
        errors,
        skipped,
        not_downloaded,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use tempfile::TempDir;

    type Hook = Box<dyn FnMut(&Path)>;
    thread_local! {
        static BEFORE_READ: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
    }

    /// Called by `normalize_directory` right before it reads a folder.
    pub(super) fn before_read(dir: &Path) {
        BEFORE_READ.with(|h| {
            if let Some(hook) = h.borrow_mut().as_mut() {
                hook(dir);
            }
        });
    }

    fn set_before_read(hook: Option<Hook>) {
        BEFORE_READ.with(|h| *h.borrow_mut() = hook);
    }

    fn nfd(s: &str) -> String {
        s.nfd().collect()
    }

    /// A folder replaced by a symlink after it was found is not read.
    #[test]
    fn directory_walk_does_not_follow_swapped_folder() {
        let (t, o) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let root = fs::canonicalize(t.path()).unwrap();
        let outside = fs::canonicalize(o.path()).unwrap();
        create_nfd_file(&outside, "밖.txt");
        let a = root.join("a");
        fs::create_dir(&a).unwrap();
        create_nfd_file(&a, "안.txt");
        let (a2, outside2) = (a.clone(), outside.clone());
        set_before_read(Some(Box::new(move |dir| {
            if dir == a2 {
                fs::rename(&a2, a2.with_file_name("moved")).unwrap();
                std::os::unix::fs::symlink(&outside2, &a2).unwrap();
            }
        })));
        let result = normalize_directory(
            &root,
            true,
            NormalizationTarget::NFC,
            &ProtectRules::empty(),
            false,
        );
        set_before_read(None);
        assert!(result.unwrap().converted.is_empty());
        assert_eq!(nfd_names_under(&outside), 1);
    }

    /// A rename seen to stick in one direction does not vouch for the other.
    #[test]
    fn verified_per_direction() {
        let key = VolumeKey {
            dev: u64::MAX - 100,
            fstype: "smbfs".to_string(),
            mount: PathBuf::from("/nonexistent/verified-per-direction-test"),
        };
        assert_eq!(seen_kept(&(key.clone(), true)), None);
        mark_verified((key.clone(), true));
        assert_eq!(seen_kept(&(key.clone(), true)), Some(true));
        assert_eq!(seen_kept(&(key, false)), None);
    }

    /// A volume seen to refuse one direction still gets renames the other way; only
    /// volumes known up front by their type are skipped whole.
    #[test]
    fn not_kept_per_direction() {
        let volume = Volume {
            key: VolumeKey {
                dev: u64::MAX - 101,
                fstype: "ntfs".to_string(),
                mount: PathBuf::from("/nonexistent/not-kept-per-direction-test"),
            },
            local: true,
        };
        learn_not_kept(&volume, (volume.key.clone(), false));
        assert_eq!(seen_kept(&(volume.key.clone(), false)), Some(false));
        assert_eq!(seen_kept(&(volume.key.clone(), true)), None);
        assert_eq!(
            volume_kind(&volume, Path::new("/nonexistent")),
            VolumeKind::Normal
        );
        // Not learned for network volumes or APFS.
        for (fstype, local) in [("smbfs", false), ("apfs", true)] {
            let other = Volume {
                key: VolumeKey {
                    fstype: fstype.to_string(),
                    ..volume.key.clone()
                },
                local,
            };
            learn_not_kept(&other, (other.key.clone(), false));
            assert_eq!(seen_kept(&(other.key, false)), None, "{fstype}");
        }
    }

    /// A folder conversion skips renames a network volume does not keep only after
    /// two in a row; one that sticks starts the count again.
    #[test]
    fn not_kept_memo_needs_two_in_a_row() {
        let key: RenameKey = (
            VolumeKey {
                dev: u64::MAX - 102,
                fstype: "smbfs".to_string(),
                mount: PathBuf::from("/nonexistent/not-kept-memo-test"),
            },
            true,
        );
        let other = (key.0.clone(), false);
        let memo = NotKeptMemo::default();
        memo.record(&key, false);
        assert!(!memo.known(&key));
        memo.record(&key, true);
        memo.record(&key, false);
        assert!(!memo.known(&key));
        memo.record(&key, false);
        assert!(memo.known(&key));
        // Per direction, and only for this memo (one conversion).
        assert!(!memo.known(&other));
        assert!(!NotKeptMemo::default().known(&key));
        assert_eq!(seen_kept(&key), None);
    }

    /// Volumes that are never renamed on are known from their file system type.
    #[test]
    fn volume_kind_by_file_system_type() {
        let kind = |fstype: &str, n: u64| {
            let volume = Volume {
                key: VolumeKey {
                    dev: u64::MAX - n,
                    fstype: fstype.to_string(),
                    mount: PathBuf::from(format!("/nonexistent/volume-kind-test-{n}")),
                },
                local: true,
            };
            volume_kind(&volume, Path::new("/nonexistent"))
        };
        assert_eq!(kind("exfat", 1), VolumeKind::NotKept);
        assert_eq!(kind("msdos", 2), VolumeKind::NotKept);
        assert_eq!(kind("udf", 3), VolumeKind::NotKept);
        assert_eq!(kind("hfs", 4), VolumeKind::Hfs);
        assert_eq!(kind("smbfs", 5), VolumeKind::Normal);
        assert_eq!(VolumeKind::NotKept.skip_reason(), Some(SkipReason::NotKept));
    }

    /// A dry run lists exactly what the conversion then renames.
    #[test]
    fn dry_run_lists_what_is_converted() {
        // Not `.tmpXXXX`, which `.*` would protect.
        let t = protect_tempdir();
        let root = fs::canonicalize(t.path()).unwrap();
        build_protect_tree(&root);
        let sub = root.join(nfd("폴더")).join(nfd("안쪽"));
        fs::create_dir_all(&sub).unwrap();
        create_nfd_file(&sub, "깊은.txt");
        std::os::unix::fs::symlink(&sub, root.join(nfd("링크"))).unwrap();
        let rules = protect_rules(&["*.app", ".*"]);
        let run = |dry_run| {
            let r = normalize_directory(&root, true, NormalizationTarget::NFC, &rules, dry_run)
                .unwrap();
            // A dry run does not rename parents, so compare in NFC.
            let mut v: Vec<String> = r
                .converted
                .into_iter()
                .map(|c| c.to.to_string_lossy().nfc().collect())
                .collect();
            v.sort();
            (v, r.skipped)
        };
        let planned = run(true);
        let before = nfd_names_under(&root);
        let done = run(false);
        assert!(nfd_names_under(&root) < before);
        assert_eq!(planned, done);
        assert_eq!(planned.0.len(), 6);
    }

    /// A name reached through a symlinked folder is still converted in Name mode,
    /// while `rename_checked` itself refuses to follow it.
    #[test]
    fn name_mode_through_a_symlinked_folder() {
        let t = TempDir::new().unwrap();
        let root = fs::canonicalize(t.path()).unwrap();
        let real = root.join("real");
        fs::create_dir(&real).unwrap();
        create_nfd_file(&real, "안.txt");
        std::os::unix::fs::symlink(&real, root.join("lnk")).unwrap();
        let via_link = root.join("lnk").join(nfd("안.txt"));
        assert!(matches!(
            rename_checked(&via_link, "안.txt"),
            RenameOutcome::Gone
        ));
        let r = normalize_single_file(&via_link, NormalizationTarget::NFC, &ProtectRules::empty())
            .unwrap()
            .expect("renamed");
        assert_eq!(r.to, real.join("안.txt"));
        assert_eq!(nfd_names_under(&real), 0);
    }

    /// `link/` and `link/.` mean the folder the link points to, never a sibling
    /// that happens to have the target's name.
    #[test]
    fn name_mode_trailing_slash_follows_the_link() {
        let t = TempDir::new().unwrap();
        let root = fs::canonicalize(t.path()).unwrap();
        let target = root.join("a").join(nfd("폴더"));
        fs::create_dir_all(&target).unwrap();
        let sibling = root.join(nfd("폴더"));
        fs::create_dir(&sibling).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        for form in ["link/", "link/."] {
            let r = normalize_single_file(
                &root.join(form),
                NormalizationTarget::NFC,
                &ProtectRules::empty(),
            )
            .unwrap()
            .expect("renamed");
            assert_eq!(r.to, root.join("a").join("폴더"));
            // Back to NFD for the next form.
            fs::rename(&r.to, &target).unwrap();
            assert_eq!(nfd_names_under(&root), 2, "{form}");
        }
    }

    /// Create a file with NFD filename in the given directory.
    fn create_nfd_file(dir: &Path, name: &str) -> PathBuf {
        let nfd_name = nfd(name);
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
        let nfd_dir = temp.path().join(nfd("폴더"));
        fs::create_dir(&nfd_dir).unwrap();
        let sub = nfd_dir.join("sub");
        fs::create_dir(&sub).unwrap();
        let result = normalize_single_file(
            &sub.join(".."),
            NormalizationTarget::NFC,
            &ProtectRules::empty(),
        )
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
                let nfd_name = nfd(&name);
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
                // And back to NFD (checked separately from renames to NFC).
                let back = rename_checked(&dir.join(&name), &nfd_name);
                println!("{} {kind} back to NFD: {back:?}", dir.display());
                clean();
            }
        }
    }

    #[test]
    fn test_get_actual_file_name_returns_nfd() {
        let temp = TempDir::new().unwrap();
        let nfd_name = nfd("카페.txt");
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
        let link_name = nfd("링크");
        let link = temp.path().join(&link_name);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        // The link's own name, not its target's.
        assert_eq!(get_actual_file_name(&link).unwrap(), link_name);

        let fifo_name = nfd("파이프");
        let fifo = temp.path().join(&fifo_name);
        let c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c` is a valid NUL-terminated C string.
        let rc = unsafe { libc::mkfifo(c.as_ptr(), 0o600) };
        assert_eq!(rc, 0);
        // Returns without blocking.
        assert_eq!(get_actual_file_name(&fifo).unwrap(), fifo_name);

        let missing = get_actual_file_name(&temp.path().join("missing")).unwrap_err();
        assert!(missing.is_gone());
    }

    /// The stored name of the item itself, in a folder resolved through symlinks.
    #[test]
    fn stored_path_forms() {
        let temp = TempDir::new().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let real = root.join("real");
        fs::create_dir(&real).unwrap();
        let file = create_nfd_file(&real, "안.txt");
        std::os::unix::fs::symlink(&real, root.join("lnk")).unwrap();
        std::os::unix::fs::symlink(&file, real.join("to-file")).unwrap();

        // Typed in NFC through a symlinked folder: the stored NFD name in the real one.
        assert_eq!(stored_path(&root.join("lnk").join("안.txt")).unwrap(), file);
        // A symlink at the end keeps its own name.
        assert_eq!(
            stored_path(&real.join("to-file")).unwrap(),
            real.join("to-file")
        );
        // Ending in `..`: the folder it leads to.
        assert_eq!(stored_path(&real.join("..")).unwrap(), root);
        assert!(stored_path(&real.join("missing")).unwrap_err().is_gone());
        assert_eq!(stored_path(Path::new("/")).unwrap(), Path::new("/"));

        // `link/` and `link/.`: the folder the link leads to, never a sibling with
        // the target's name; `link` alone is the link itself.
        let target = root.join("a").join(nfd("폴더"));
        fs::create_dir_all(&target).unwrap();
        fs::create_dir(root.join(nfd("폴더"))).unwrap();
        std::os::unix::fs::symlink(&target, root.join("link")).unwrap();
        for form in ["link/", "link/."] {
            assert_eq!(stored_path(&root.join(form)).unwrap(), target, "{form}");
        }
        assert_eq!(stored_path(&root.join("link")).unwrap(), root.join("link"));
    }

    /// `/` has no name of its own to convert.
    #[test]
    fn name_mode_on_the_root_does_nothing() {
        for p in ["/", "/.."] {
            let p = Path::new(p);
            assert!(
                normalize_single_file(p, NormalizationTarget::NFC, &ProtectRules::empty())
                    .unwrap()
                    .is_none()
            );
            assert!(
                preview_single_file(p, NormalizationTarget::NFD, &ProtectRules::empty())
                    .unwrap()
                    .is_none()
            );
        }
    }

    /// A folder walk passes over mount points and vanished items without a report,
    /// but reports every other skip.
    #[test]
    fn walk_leaves_out_mount_points() {
        assert!(left_out_of_walk(&RenameOutcome::Gone));
        assert!(left_out_of_walk(&RenameOutcome::Skipped(
            SkipReason::MountPoint
        )));
        for reason in [
            SkipReason::TargetExists,
            SkipReason::Hfs,
            SkipReason::CaseSensitive,
            SkipReason::NotKept,
        ] {
            assert!(!left_out_of_walk(&RenameOutcome::Skipped(reason)));
        }
        assert!(!left_out_of_walk(&RenameOutcome::Failed(
            std::io::Error::other("x")
        )));
    }

    /// A mount point is never renamed (`/dev` is one on macOS), and a dry run says
    /// so too.
    #[test]
    fn mount_points_are_skipped() {
        assert!(matches!(
            predict_rename(Path::new("/"), Path::new("/dev"), "dev2"),
            RenameOutcome::Skipped(SkipReason::MountPoint)
        ));
        assert!(matches!(
            rename_checked(Path::new("/dev"), "dev2"),
            RenameOutcome::Skipped(SkipReason::MountPoint)
        ));
        assert_eq!(
            SkipReason::MountPoint.to_string(),
            "the item is a mount point (its name belongs to the volume mounted there)"
        );
        // An ordinary folder is not one.
        let temp = TempDir::new().unwrap();
        let dir = fs::canonicalize(temp.path()).unwrap();
        let sub = dir.join(nfd("폴더"));
        fs::create_dir(&sub).unwrap();
        assert!(!is_mount_point(&dir, &fs::symlink_metadata(&sub).unwrap()));
    }

    /// A folder on the way that became a file: the item is gone, not an error.
    #[test]
    fn folder_replaced_by_a_file_is_gone() {
        let temp = TempDir::new().unwrap();
        let dir = fs::canonicalize(temp.path()).unwrap();
        File::create(dir.join("f")).unwrap();
        let path = dir.join("f").join(nfd("안.txt"));
        assert!(get_actual_file_name(&path).unwrap_err().is_gone());
        assert!(matches!(
            rename_checked(&path, "안.txt"),
            RenameOutcome::Gone
        ));
        assert!(matches!(
            predict_rename(&dir.join("f"), &path, "안.txt"),
            RenameOutcome::Gone
        ));
    }

    /// A new name that is another hard link of the same file is a taken name: rename(2)
    /// would do nothing and still succeed. Its own name in another form is not.
    #[test]
    fn hard_link_with_the_new_name_is_not_renamed() {
        let temp = TempDir::new().unwrap();
        let dir = fs::canonicalize(temp.path()).unwrap();
        let (a, b) = (dir.join("a"), dir.join("b"));
        File::create(&a).unwrap();
        fs::hard_link(&a, &b).unwrap();
        assert!(matches!(
            rename_checked(&a, "b"),
            RenameOutcome::Skipped(SkipReason::TargetExists)
        ));
        assert!(a.exists() && b.exists());
        assert!(matches!(
            predict_rename(&dir, &a, "b"),
            RenameOutcome::Skipped(SkipReason::TargetExists)
        ));
        let c = |p: &Path| CString::new(p.as_os_str().as_bytes()).unwrap();
        let meta = fs::symlink_metadata(&a).unwrap();
        for apfs in [true, false] {
            assert!(
                matches!(
                    rename_after_check(&a, &b, &meta, apfs, &c(&a), &c(&b)),
                    Err(Refused::TargetExists)
                ),
                "apfs: {apfs}"
            );
        }
        // A free name is taken by the fallback.
        let (x, y) = (dir.join("x"), dir.join("y"));
        File::create(&x).unwrap();
        let meta = fs::symlink_metadata(&x).unwrap();
        assert!(rename_after_check(&x, &y, &meta, true, &c(&x), &c(&y)).is_ok());
        assert!(y.exists() && !x.exists());

        // An NFD name with a link in another folder: its NFC form is the item itself.
        let file = create_nfd_file(&dir, "안.txt");
        let other = dir.join("other");
        fs::create_dir(&other).unwrap();
        fs::hard_link(&file, other.join("link")).unwrap();
        let meta = fs::symlink_metadata(&file).unwrap();
        assert!(!other_link_named(&file, &dir.join("안.txt"), &meta, true));
        assert!(!other_link_named(&file, &dir.join("안.txt"), &meta, false));
        assert!(matches!(
            predict_rename(&dir, &file, "안.txt"),
            RenameOutcome::Renamed(_)
        ));
    }

    #[test]
    fn only_a_missing_name_is_free() {
        let err = |code| Err(std::io::Error::from_raw_os_error(code));
        assert!(matches!(name_holder(err(libc::ENOENT)), Ok(None)));
        for code in [libc::EIO, libc::EACCES, libc::ENOTDIR] {
            match name_holder(err(code)) {
                Err(e) => assert_eq!(e.raw_os_error(), Some(code)),
                Ok(_) => panic!("errno {code} counted as free"),
            }
        }
        let temp = TempDir::new().unwrap();
        assert!(matches!(
            name_holder(fs::symlink_metadata(temp.path())),
            Ok(Some(_))
        ));
    }

    /// A new name that cannot be looked up (too long here) is not free: the prediction
    /// fails, as the rename does.
    #[test]
    fn predict_rename_fails_on_a_name_it_cannot_look_up() {
        let temp = TempDir::new().unwrap();
        let dir = fs::canonicalize(temp.path()).unwrap();
        let x = dir.join("x");
        File::create(&x).unwrap();
        let too_long = "a".repeat(256);
        match predict_rename(&dir, &x, &too_long) {
            RenameOutcome::Failed(e) => assert_eq!(e.raw_os_error(), Some(libc::ENAMETOOLONG)),
            other => panic!("unexpected {other:?}"),
        }
        match rename_checked(&x, &too_long) {
            RenameOutcome::Failed(e) => assert_eq!(e.raw_os_error(), Some(libc::ENAMETOOLONG)),
            other => panic!("unexpected {other:?}"),
        }
        assert!(x.exists());
    }

    /// Renames that check the target themselves never replace each other.
    #[test]
    fn checked_renames_never_replace_each_other() {
        let temp = TempDir::new().unwrap();
        let dir = fs::canonicalize(temp.path()).unwrap();
        let target = dir.join("t");
        let c = |p: &Path| CString::new(p.as_os_str().as_bytes()).unwrap();
        let sources: Vec<PathBuf> = (0..8).map(|i| dir.join(format!("s{i}"))).collect();
        for (i, s) in sources.iter().enumerate() {
            fs::write(s, i.to_string()).unwrap();
        }
        let barrier = std::sync::Barrier::new(sources.len());
        let renamed = std::thread::scope(|scope| {
            let handles: Vec<_> = sources
                .iter()
                .map(|s| {
                    let (barrier, target) = (&barrier, &target);
                    scope.spawn(move || {
                        let meta = fs::symlink_metadata(s).unwrap();
                        barrier.wait();
                        match rename_after_check(s, target, &meta, true, &c(s), &c(target)) {
                            Ok(()) => true,
                            Err(Refused::TargetExists) => false,
                            Err(Refused::Io(e)) => panic!("{e}"),
                        }
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .filter(|&ok| ok)
                .count()
        });
        assert_eq!(renamed, 1);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), sources.len());
    }

    #[test]
    fn rename_checked_converts_and_reports_gone() {
        let temp = TempDir::new().unwrap();
        // Real path: renames follow no symlink (`/var` is one).
        let dir = fs::canonicalize(temp.path()).unwrap();
        let path = create_nfd_file(&dir, "카페.txt");
        let nfc = NormalizationTarget::NFC.convert(&path.file_name().unwrap().to_string_lossy());
        match rename_checked(&path, &nfc) {
            RenameOutcome::Renamed(new) => assert_eq!(new, dir.join(&nfc)),
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(
            rename_checked(&dir.join("missing"), "x"),
            RenameOutcome::Gone
        ));
        // A different item with the target name is never overwritten.
        File::create(dir.join("a")).unwrap();
        File::create(dir.join("b")).unwrap();
        assert!(matches!(
            rename_checked(&dir.join("a"), "b"),
            RenameOutcome::Skipped(SkipReason::TargetExists)
        ));
    }

    #[test]
    fn test_normalize_single_file_converts_to_nfc() {
        let temp = TempDir::new().unwrap();
        let path = create_nfd_file(temp.path(), "테스트.txt");

        normalize_single_file(&path, NormalizationTarget::NFC, &ProtectRules::empty()).unwrap();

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
        let sub = temp.path().join(nfd("서브폴더"));
        fs::create_dir(&sub).unwrap();
        create_nfd_file(temp.path(), "파일1.txt");
        create_nfd_file(&sub, "파일2.txt");

        normalize_directory(
            temp.path(),
            true,
            NormalizationTarget::NFC,
            &ProtectRules::empty(),
            false,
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
        normalize_single_file(&path, NormalizationTarget::NFC, &ProtectRules::empty()).unwrap();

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
        let normal = root.join(nfd("일반"));
        fs::create_dir(&normal).unwrap();
        create_nfd_file(&normal, "한글.txt");
    }

    fn nfd_names_under(dir: &Path) -> usize {
        let mut count = 0;
        for entry in fs::read_dir(dir).unwrap().filter_map(|e| e.ok()) {
            if !is_composed(&entry.file_name().to_string_lossy()) {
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
        let temp = protect_tempdir();
        build_protect_tree(temp.path());

        let rules = protect_rules(&["*.app", ".*"]);
        let result =
            normalize_directory(temp.path(), true, NormalizationTarget::NFC, &rules, false)
                .unwrap();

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
            false,
        )
        .unwrap();
        assert!(result.skipped.is_empty());
        assert_eq!(nfd_names_under(temp.path()), 0);
    }

    /// A temporary folder whose own name no test pattern matches (`TempDir::new`
    /// names it `.tmpXXXX`, which `.*` protects).
    fn protect_tempdir() -> TempDir {
        tempfile::Builder::new()
            .prefix("nfd2nfc-")
            .tempdir()
            .unwrap()
    }

    fn refusal(err: NormalizerError) -> (String, bool) {
        match err {
            NormalizerError::Protected {
                pattern, inside, ..
            } => (pattern, inside),
            other => panic!("not refused as protected: {other}"),
        }
    }

    /// With protection, a target that is protected or lies inside a protected
    /// location is refused, dry run too, and nothing is renamed.
    #[test]
    fn a_protected_target_is_refused() {
        let t = protect_tempdir();
        let root = fs::canonicalize(t.path()).unwrap();
        let app = root.join("Foo.app");
        let sub = app.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let file = create_nfd_file(&app, "한글.txt");
        create_nfd_file(&sub, "안.txt");
        let rules = protect_rules(&["*.app"]);
        let folder = |path: &Path, rules: &ProtectRules, dry_run| {
            normalize_directory(path, true, NormalizationTarget::NFC, rules, dry_run)
        };
        for dry_run in [false, true] {
            let err = folder(&app, &rules, dry_run).unwrap_err();
            assert_eq!(refusal(err), ("*.app".to_string(), false));
            let err = folder(&sub, &rules, dry_run).unwrap_err();
            assert_eq!(refusal(err), ("*.app".to_string(), true));
        }
        // A path pattern naming the target itself.
        let app_text = app.to_str().unwrap();
        let err = folder(&app, &protect_rules(&[app_text]), false).unwrap_err();
        assert_eq!(refusal(err), (app_text.to_string(), false));
        // Name mode: the file lies in a protected folder; the folder is protected.
        let name = |path: &Path, rules: &ProtectRules| {
            normalize_single_file(path, NormalizationTarget::NFC, rules)
        };
        let err = name(&file, &rules).unwrap_err();
        assert_eq!(refusal(err), ("*.app".to_string(), true));
        let err = preview_single_file(&file, NormalizationTarget::NFC, &rules).unwrap_err();
        assert_eq!(refusal(err), ("*.app".to_string(), true));
        let err = name(&app, &rules).unwrap_err();
        assert_eq!(refusal(err), ("*.app".to_string(), false));
        assert_eq!(nfd_names_under(&root), 2);
        // Without protection, it converts.
        assert!(name(&file, &ProtectRules::empty()).unwrap().is_some());
        let r = folder(&app, &ProtectRules::empty(), false).unwrap();
        assert_eq!(r.converted.len(), 1);
        assert_eq!(nfd_names_under(&root), 0);
    }

    /// Inside a watched folder, a target is judged from that folder, as the
    /// watcher judges it; a watched folder's own name from the folder it lies in.
    #[test]
    fn a_target_inside_a_watch_root_is_judged_from_it() {
        let t = protect_tempdir();
        let root = fs::canonicalize(t.path()).unwrap();
        let w = root.join("w");
        let watched = w.join(nfd("감시"));
        let other = w.join("other");
        fs::create_dir_all(&watched).unwrap();
        fs::create_dir_all(&other).unwrap();
        create_nfd_file(&watched, "안.txt");
        create_nfd_file(&other, "밖.txt");
        let w_text = w.to_str().unwrap();
        let rules = protect_rules(&[w_text]).with_watch_roots([watched.clone()]);
        let folder = |path: &Path, dry_run| {
            normalize_directory(path, true, NormalizationTarget::NFC, &rules, dry_run)
        };
        let err = folder(&other, false).unwrap_err();
        assert_eq!(refusal(err), (w_text.to_string(), true));
        // Its own name follows the rules of the folder it lies in.
        let err = normalize_single_file(&watched, NormalizationTarget::NFC, &rules).unwrap_err();
        assert_eq!(refusal(err), (w_text.to_string(), true));
        assert_eq!(nfd_names_under(&root), 3);
        assert_eq!(folder(&watched, true).unwrap().converted.len(), 1);
        let inner = watched.join(nfd("안.txt"));
        let r = normalize_single_file(&inner, NormalizationTarget::NFC, &rules).unwrap();
        assert!(r.is_some());
        assert_eq!(nfd_names_under(&root), 2);
    }

    /// A `watch_top_level` folder judges only what the watcher decides by it: the
    /// items directly in it. A recursive conversion of it, and what lies deeper, are
    /// judged from the folders around it.
    #[test]
    fn a_top_level_watch_root_judges_only_its_own_items() {
        let t = protect_tempdir();
        let root = fs::canonicalize(t.path()).unwrap();
        let app = root.join("Foo.app");
        let sub = app.join("Sub");
        fs::create_dir_all(&sub).unwrap();
        let direct = create_nfd_file(&app, "바로.txt");
        let deep = create_nfd_file(&sub, "깊이.txt");
        let rules = protect_rules(&["*.app"]).with_top_level_roots([app.clone()]);
        let folder = |path: &Path, recursive| {
            normalize_directory(path, recursive, NormalizationTarget::NFC, &rules, true)
        };

        let err = folder(&app, true).unwrap_err();
        assert_eq!(refusal(err), ("*.app".to_string(), false));
        let err = folder(&sub, false).unwrap_err();
        assert_eq!(refusal(err), ("*.app".to_string(), true));
        let err = preview_single_file(&deep, NormalizationTarget::NFC, &rules).unwrap_err();
        assert_eq!(refusal(err), ("*.app".to_string(), true));

        let top = folder(&app, false).unwrap();
        assert_eq!(top.converted.len(), 1);
        assert!(
            preview_single_file(&direct, NormalizationTarget::NFC, &rules)
                .unwrap()
                .is_some()
        );
        assert_eq!(nfd_names_under(&root), 2, "dry runs only");
    }

    /// A target that is not protected still skips the protected items inside it.
    #[test]
    fn an_unprotected_target_keeps_skipping_inside() {
        let t = protect_tempdir();
        let root = fs::canonicalize(t.path()).unwrap();
        build_protect_tree(&root);
        let rules = protect_rules(&["*.app"]);
        let r = normalize_directory(&root, true, NormalizationTarget::NFC, &rules, false).unwrap();
        assert_eq!(r.skipped, vec![root.join("Foo.app")]);
        assert_eq!(nfd_names_under(&root), 1);
    }

    /// A file has no contents to convert.
    #[test]
    fn normalize_directory_refuses_a_file() {
        let temp = TempDir::new().unwrap();
        let file = create_nfd_file(temp.path(), "파일.txt");
        for dry_run in [false, true] {
            let err = normalize_directory(
                &file,
                true,
                NormalizationTarget::NFC,
                &ProtectRules::empty(),
                dry_run,
            )
            .unwrap_err();
            assert!(matches!(err, NormalizerError::NotADirectory(_)), "{err}");
        }
        assert_eq!(nfd_names_under(temp.path()), 1);
    }

    /// A subfolder that cannot be looked up is reported, once per path.
    #[test]
    fn subfolder_that_cannot_be_looked_up_is_an_error() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let locked = root.join("locked");
        fs::create_dir_all(locked.join("sub")).unwrap();
        let nfd_sub = locked.join(nfd("폴더"));
        fs::create_dir(&nfd_sub).unwrap();
        // Readable but not searchable: listed, but its items cannot be looked up.
        let set_mode = |mode| fs::set_permissions(&locked, fs::Permissions::from_mode(mode));
        set_mode(0o400).unwrap();
        if fs::symlink_metadata(locked.join("sub")).is_ok() {
            // Root: permissions do not stop it.
            set_mode(0o700).unwrap();
            return;
        }
        let results: Vec<_> = [false, true]
            .into_iter()
            .map(|dry_run| {
                normalize_directory(
                    &root,
                    true,
                    NormalizationTarget::NFC,
                    &ProtectRules::empty(),
                    dry_run,
                )
            })
            .collect();
        set_mode(0o700).unwrap();
        for result in results {
            let errors = result.unwrap().errors;
            let at = |p: &Path| errors.iter().filter(|e| e.path == p).count();
            assert!(
                errors
                    .iter()
                    .any(|e| e.path == locked.join("sub") && e.error.contains("Permission denied")),
                "{errors:?}"
            );
            assert_eq!(at(&locked.join("sub")), 1, "{errors:?}");
            assert_eq!(at(&nfd_sub), 1, "{errors:?}");
        }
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
            normalize_directory(&indirect, true, NormalizationTarget::NFC, &rules, false).unwrap();
        assert_eq!(result.skipped.len(), 1);
        assert_eq!(nfd_names_under(&keep), 1);
    }

    /// The characters a conversion leaves alone are exactly those NFC changes on
    /// their own.
    #[test]
    fn changed_alone_is_what_nfc_changes_alone() {
        let mut count = 0;
        for c in (0..=0x10FFFF).filter_map(char::from_u32) {
            let alone = c.to_string();
            assert_eq!(
                changed_alone(c),
                alone.nfc().collect::<String>() != alone,
                "U+{:04X}",
                c as u32
            );
            count += usize::from(changed_alone(c));
        }
        // Unicode 17.0 (unicode-normalization 0.1.25); a new table may change it.
        assert_eq!(count, 1120);
    }

    /// Text without `changed_alone` characters converts as in plain NFC and NFD,
    /// characters NFC changes on their own are never changed, and
    /// `needs_conversion` tells whether `convert` changes a name.
    #[test]
    fn conversion_changes_only_decomposed_parts() {
        let (to_nfc, to_nfd) = (NormalizationTarget::NFC, NormalizationTarget::NFD);
        let consistent = |s: &str| {
            for target in [to_nfc, to_nfd] {
                assert_eq!(
                    target.needs_conversion(s),
                    target.convert(s) != s,
                    "{target} {s:?}"
                );
            }
        };
        for c in (0..=0x10FFFF).filter_map(char::from_u32) {
            let s = c.to_string();
            let (nfc, nfd): (String, String) = (s.nfc().collect(), s.nfd().collect());
            let marked = unicode_normalization::char::canonical_combining_class(c) != 0;
            if !marked && nfc == s && nfd == s {
                // Nothing to compose or decompose: the same either way.
                assert!(!to_nfc.needs_conversion(&s) && !to_nfd.needs_conversion(&s));
                continue;
            }
            if changed_alone(c) {
                assert_eq!(to_nfc.convert(&s), s, "U+{:04X}", c as u32);
                assert_eq!(to_nfd.convert(&s), s, "U+{:04X}", c as u32);
            } else {
                assert_eq!(to_nfc.convert(&nfd), nfc, "U+{:04X}", c as u32);
                assert_eq!(to_nfd.convert(&s), nfd, "U+{:04X}", c as u32);
                assert_eq!(
                    to_nfc.convert(&to_nfd.convert(&s)),
                    nfc,
                    "U+{:04X}",
                    c as u32
                );
            }
            consistent(&s);
            consistent(&nfd);
        }
    }

    /// On names mixing characters NFC changes on their own (starters and combining
    /// marks among them) with letters and marks that compose: `needs_conversion`
    /// tells whether `convert` changes a name, both forms are stable and lead to each
    /// other, characters NFC changes on their own stay in order, and a name without
    /// them converts as in plain NFC and NFD.
    #[test]
    fn mixed_names_convert_consistently() {
        let (to_nfc, to_nfd) = (NormalizationTarget::NFC, NormalizationTarget::NFD);
        // Changed alone: U+FA19, U+212B, U+2126, U+0340, U+0341, U+0343, U+0344,
        // U+0958, U+0F73, U+0F75, U+2000, U+2ADC. The rest compose or stay.
        let pool: Vec<char> = "\u{FA19}\u{212B}\u{2126}\u{0340}\u{0341}\u{0343}\u{0344}\
            \u{0958}\u{0F73}\u{0F75}\u{2000}\u{2ADC}\u{0300}\u{0301}\u{0316}\u{0308}\
            \u{030A}\u{0338}\u{3099}\u{093C}aeA=\u{1100}\u{1161}\u{11AB}\u{AC00}\u{304B}\
            \u{03A9}\u{0915}\u{0F71}\u{0F72}\u{0F80}\u{00C5}\u{2260}"
            .chars()
            .collect();
        let kept = |s: &str| s.chars().filter(|&c| changed_alone(c)).collect::<String>();
        // xorshift64, fixed seed: the same names on every run.
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };
        for _ in 0..200_000 {
            let len = 1 + next(7);
            let s: String = (0..len).map(|_| pool[next(pool.len())]).collect();
            let (c, d) = (to_nfc.convert(&s), to_nfd.convert(&s));
            assert_eq!(to_nfc.needs_conversion(&s), c != s, "{s:?}");
            assert_eq!(to_nfd.needs_conversion(&s), d != s, "{s:?}");
            assert_eq!(to_nfc.convert(&c), c, "{s:?}");
            assert_eq!(to_nfd.convert(&d), d, "{s:?}");
            assert_eq!(to_nfc.convert(&d), c, "{s:?}");
            assert_eq!(to_nfd.convert(&c), d, "{s:?}");
            assert!(is_composed(&c), "{s:?}");
            assert_eq!(compose(&s), c, "{s:?}");
            assert_eq!(kept(&c), kept(&s), "{s:?}");
            assert_eq!(kept(&d), kept(&s), "{s:?}");
            if kept(&s).is_empty() {
                assert_eq!(c, s.nfc().collect::<String>(), "{s:?}");
                assert_eq!(d, s.nfd().collect::<String>(), "{s:?}");
            }
        }
    }

    #[test]
    fn compatibility_ideographs_and_signs_are_kept() {
        let (to_nfc, to_nfd) = (NormalizationTarget::NFC, NormalizationTarget::NFD);
        for kept in [
            "\u{FA19}社.txt",
            "\u{212B}.txt",
            "\u{2126}",
            "Ka\u{2000}b",
            "\u{0958}",
        ] {
            for target in [to_nfc, to_nfd] {
                assert!(!target.needs_conversion(kept), "{target} {kept:?}");
                assert_eq!(target.convert(kept), kept);
            }
            assert!(is_composed(kept));
            assert_eq!(compose(kept), kept);
        }
        // Decomposed parts around them are still composed, and the other way round.
        let composed = "한글\u{FA19}が\u{212B}.txt";
        let decomposed = format!("{}\u{FA19}{}\u{212B}.txt", nfd("한글"), nfd("が"));
        assert!(to_nfc.needs_conversion(&decomposed));
        assert!(!is_composed(&decomposed));
        assert_eq!(to_nfc.convert(&decomposed), composed);
        assert_eq!(compose(&decomposed), composed);
        assert!(to_nfd.needs_conversion(composed));
        assert_eq!(to_nfd.convert(composed), decomposed);
    }

    /// A name Finder stored (standard NFD: it replaces U+FA19 with U+795E and
    /// decomposes U+2260 and U+212B) converts exactly as in plain NFC.
    #[test]
    fn finder_names_convert_as_plain_nfc() {
        let (to_nfc, to_nfd) = (NormalizationTarget::NFC, NormalizationTarget::NFD);
        let stored =
            "nfdtest-\u{795E}-\u{1112}\u{1161}\u{11AB}\u{1100}\u{1173}\u{11AF}-=\u{0338}-A\u{030A}";
        let composed = "nfdtest-\u{795E}-\u{D55C}\u{AE00}-\u{2260}-\u{C5}";
        assert_eq!(stored.nfc().collect::<String>(), composed);
        assert!(to_nfc.needs_conversion(stored));
        assert!(!is_composed(stored));
        assert_eq!(to_nfc.convert(stored), composed);
        assert_eq!(compose(stored), composed);
        assert_eq!(to_nfc.convert("a=\u{0338}b"), "a\u{2260}b");
        assert_eq!(to_nfd.convert("a\u{2260}b"), "a=\u{0338}b");
    }

    /// A folder conversion leaves a name with only compatibility ideographs as it is
    /// and composes the decomposed parts of another, keeping its ideograph.
    #[test]
    fn directory_conversion_keeps_compatibility_ideographs() {
        let temp = TempDir::new().unwrap();
        let only = "\u{FA19}社.txt";
        let mixed = format!("{}\u{FA19}.txt", nfd("한글"));
        File::create(temp.path().join(only)).unwrap();
        File::create(temp.path().join(&mixed)).unwrap();
        let names = || {
            let mut names: Vec<String> = fs::read_dir(temp.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        let rules = ProtectRules::empty();
        let convert = |dry_run| {
            normalize_directory(
                temp.path(),
                false,
                NormalizationTarget::NFC,
                &rules,
                dry_run,
            )
            .unwrap()
        };

        let preview = convert(true);
        assert_eq!(preview.converted.len(), 1);
        assert!(preview.errors.is_empty());
        let result = convert(false);
        assert_eq!(result.converted.len(), 1);
        assert!(result.errors.is_empty());
        let mut expected = vec![only.to_string(), "한글\u{FA19}.txt".to_string()];
        expected.sort();
        assert_eq!(names(), expected);
        assert_eq!(convert(true).converted.len(), 0);
    }
}
