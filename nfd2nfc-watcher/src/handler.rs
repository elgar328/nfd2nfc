use log::{error, info};
use nfd2nfc_core::config;
use nfd2nfc_core::normalizer::{
    NormalizationTarget, RenameOutcome, get_actual_file_name, rename_checked,
};
use nfd2nfc_core::scan::RulesCell;
use nfd2nfc_core::utils::abbreviate_home_path;
use std::path::{Path, PathBuf};

/// What happened to one event path.
#[derive(Debug, PartialEq, Eq)]
pub enum Handled {
    /// Renamed; the item now lives here.
    Renamed(PathBuf),
    /// The name had nothing to compose, or the rename was not done. `failed` when that was
    /// because of an error (the change may still be pending).
    Unchanged { failed: bool },
    /// The item no longer exists.
    Gone,
}

fn get_actual_name(path: &Path) -> Result<String, Handled> {
    match get_actual_file_name(path) {
        Ok(name) => Ok(name),
        Err(e) if e.is_gone() => Err(Handled::Gone),
        Err(e) => {
            error!(
                "Failed to get file name: {} — {}",
                abbreviate_home_path(path),
                e.without_path()
            );
            Err(Handled::Unchanged { failed: true })
        }
    }
}

/// Compose the name at `path` (`NormalizationTarget::NFC`) if it is stored with
/// decomposed parts and the rules in effect right before the rename still allow it.
///
/// Blocking (file system calls): run it off the async workers.
pub fn handle_event(path: &Path, rules: &RulesCell) -> Handled {
    let actual_name = match get_actual_name(path) {
        Ok(name) => name,
        Err(handled) => return handled,
    };

    let target = NormalizationTarget::NFC;
    if !target.needs_conversion(&actual_name) {
        return Handled::Unchanged { failed: false };
    }

    let nfc_name = target.convert(&actual_name);
    // The rules are checked on the stored name too: entries are compared byte by
    // byte, and the event may name the item in another form or letter case.
    let actual_path = path.with_file_name(&actual_name);
    let (_, now) = rules.snapshot();
    if !config::should_convert_on_disk(&actual_path, now.entries(), now.protect()) {
        return Handled::Unchanged { failed: false };
    }
    let outcome = rename_checked(&actual_path, &nfc_name);

    match outcome {
        RenameOutcome::Renamed(new_path) => {
            info!("NFD→NFC: {}", abbreviate_home_path(&new_path));
            Handled::Renamed(new_path)
        }
        RenameOutcome::Gone => Handled::Gone,
        RenameOutcome::Skipped(_) => Handled::Unchanged { failed: false },
        RenameOutcome::Failed(e) => {
            error!(
                "Failed to convert {} to NFC: {}",
                abbreviate_home_path(path),
                e
            );
            Handled::Unchanged { failed: true }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfd2nfc_core::config::{ActiveEntry, PathAction};
    use nfd2nfc_core::protect::ProtectRules;
    use nfd2nfc_core::scan::ScanRules;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn a_nested_entry_folder_is_kept_whatever_form_the_event_uses() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        // NFD: e + dot below + circumflex.
        let nested = dir.join("e\u{323}\u{302}");
        std::fs::create_dir(&nested).unwrap();
        let dev = std::fs::metadata(&dir).unwrap().dev();
        let entry = |p: &Path| ActiveEntry {
            canonical: p.to_path_buf(),
            action: PathAction::Watch,
            dev,
        };
        let rules = ScanRules::from_parts(vec![entry(&dir), entry(&nested)], ProtectRules::empty());
        // The same name in a mixed form (neither NFC nor NFD), which APFS resolves.
        let event = dir.join("\u{1EB9}\u{302}");
        let handled = handle_event(&event, &RulesCell::new(rules));
        assert_eq!(handled, Handled::Unchanged { failed: false });
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![nested.file_name().unwrap().to_os_string()]);
    }

    /// Under a watch entry, a name with only compatibility ideographs is left as it
    /// is, and another with decomposed parts is composed with its ideograph kept.
    #[test]
    fn compatibility_ideographs_are_kept() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        let dev = std::fs::metadata(&dir).unwrap().dev();
        let entry = ActiveEntry {
            canonical: dir.clone(),
            action: PathAction::Watch,
            dev,
        };
        let cell = RulesCell::new(ScanRules::from_parts(vec![entry], ProtectRules::empty()));
        let names = || {
            let mut names: Vec<String> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        // U+FA19 is a CJK compatibility ideograph; "한" is written as its jamo.
        let only = "\u{FA19}\u{793E}.txt";
        let mixed = "\u{1112}\u{1161}\u{11AB}\u{FA19}.txt";
        std::fs::File::create(dir.join(only)).unwrap();
        std::fs::File::create(dir.join(mixed)).unwrap();

        let handled = handle_event(&dir.join(only), &cell);
        assert_eq!(handled, Handled::Unchanged { failed: false });
        let composed = dir.join("\u{D55C}\u{FA19}.txt");
        assert_eq!(
            handle_event(&dir.join(mixed), &cell),
            Handled::Renamed(composed)
        );
        let mut expected = vec![only.to_string(), "\u{D55C}\u{FA19}.txt".to_string()];
        expected.sort();
        assert_eq!(names(), expected);
    }
}
