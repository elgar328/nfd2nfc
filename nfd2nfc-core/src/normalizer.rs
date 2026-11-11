use crate::protect::ProtectRules;
use rayon::prelude::*;
use std::collections::VecDeque;
use std::ffi::CStr;
use std::fs::{self, File};
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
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

    #[error("Failed to get actual path: fcntl F_GETPATH failed")]
    FcntlError,

    #[error("Failed to convert path to UTF-8")]
    Utf8Error,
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

/// Get the actual file name as stored on disk using macOS fcntl F_GETPATH.
/// This is O(1) compared to O(n) directory scanning.
///
/// This is necessary because filesystem events may report paths in a different
/// Unicode normalization form than what's actually stored on disk.
pub fn get_actual_file_name(path: &Path) -> Result<String, NormalizerError> {
    let file =
        File::open(path).map_err(|e| NormalizerError::OpenError(path.display().to_string(), e))?;

    let mut buf = [0u8; libc::PATH_MAX as usize];
    let ret = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) };

    if ret == -1 {
        return Err(NormalizerError::FcntlError);
    }

    let c_str = unsafe { CStr::from_ptr(buf.as_ptr() as *const i8) };
    let full_path_str = c_str.to_str().map_err(|_| NormalizerError::Utf8Error)?;

    Path::new(full_path_str)
        .file_name()
        .and_then(|name| name.to_str())
        .map(|s| s.to_string())
        .ok_or_else(|| NormalizerError::InvalidName(path.display().to_string()))
}

/// Normalize a single file/folder name to the target normalization form.
///
/// This function uses `get_actual_file_name` to get the real filename from disk,
/// then renames it if conversion is needed.
pub fn normalize_single_file(
    target_path: &Path,
    target: NormalizationTarget,
) -> Result<Option<ConversionResult>, NormalizerError> {
    let actual_name = get_actual_file_name(target_path)?;

    if !target.needs_conversion(&actual_name) {
        return Ok(None);
    }

    let new_name = target.convert(&actual_name);
    let actual_path = target_path.with_file_name(&actual_name);
    let new_path = target_path.with_file_name(&new_name);

    fs::rename(&actual_path, &new_path).map_err(|e| NormalizerError::RenameError {
        from: actual_path.display().to_string(),
        to: new_path.display().to_string(),
        source: e,
    })?;

    Ok(Some(ConversionResult {
        from: actual_path,
        to: new_path,
    }))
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
        let renamed_path = path.with_file_name(&new_name);
        match fs::rename(&path, &renamed_path) {
            Ok(_) => (
                Ok(Some(ConversionResult {
                    from: path.clone(),
                    to: renamed_path.clone(),
                })),
                renamed_path,
            ),
            Err(e) => (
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
#[cfg(unix)]
fn is_same_filesystem(original_path: &Path, new_path: &Path) -> bool {
    let original_dev = fs::metadata(original_path).map(|m| m.dev()).unwrap_or(0);
    let new_dev = fs::metadata(new_path).map(|m| m.dev()).unwrap_or(0);
    original_dev == new_dev
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Create a file with NFD filename in the given directory.
    fn create_nfd_file(dir: &Path, name: &str) -> PathBuf {
        let nfd_name: String = name.nfd().collect();
        let path = dir.join(&nfd_name);
        File::create(&path).unwrap();
        path
    }

    #[test]
    fn test_get_actual_file_name_returns_nfd() {
        let temp = TempDir::new().unwrap();
        let nfd_name: String = "카페.txt".nfd().collect();
        let path = temp.path().join(&nfd_name);
        File::create(&path).unwrap();

        let actual = get_actual_file_name(&path).unwrap();
        assert!(!is_nfc(&actual), "Should return NFD name from disk");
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
