use log::{error, info};
use nfd2nfc_core::config;
use nfd2nfc_core::normalizer::{
    NormalizationTarget, RenameOutcome, get_actual_file_name, rename_checked,
};
use nfd2nfc_core::scan::RulesCell;
use nfd2nfc_core::utils::abbreviate_home_path;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// What happened to one event path.
#[derive(Debug, PartialEq, Eq)]
pub enum Handled {
    /// Renamed; the item now lives here.
    Renamed(PathBuf),
    /// The name was already NFC, or the rename was not done. `failed` when that was
    /// because of an error (the change may still be pending).
    Unchanged { failed: bool },
    /// The item no longer exists.
    Gone,
}

async fn get_actual_name(path: &Path) -> Result<String, Handled> {
    let p = path.to_path_buf();
    match tokio::task::spawn_blocking(move || get_actual_file_name(&p)).await {
        Ok(Ok(name)) => Ok(name),
        Ok(Err(e)) if e.is_gone() => Err(Handled::Gone),
        Ok(Err(e)) => {
            error!(
                "Failed to get file name: {} — {}",
                abbreviate_home_path(path),
                e.without_path()
            );
            Err(Handled::Unchanged { failed: true })
        }
        Err(e) => {
            error!("Task join error: {}", e);
            Err(Handled::Unchanged { failed: true })
        }
    }
}

/// Convert the name at `path` to NFC if it is stored in another form and the rules
/// in effect right before the rename still allow it.
pub async fn handle_event(path: PathBuf, rules: Arc<RulesCell>) -> Handled {
    let actual_name = match get_actual_name(&path).await {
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
    let outcome = tokio::task::spawn_blocking(move || {
        let (_, now) = rules.snapshot();
        config::should_convert_on_disk(&actual_path, now.entries(), now.protect())
            .then(|| rename_checked(&actual_path, &nfc_name))
    })
    .await
    .unwrap_or_else(|e| Some(RenameOutcome::Failed(std::io::Error::other(e.to_string()))));
    let Some(outcome) = outcome else {
        return Handled::Unchanged { failed: false };
    };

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
                abbreviate_home_path(&path),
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

    #[tokio::test]
    async fn a_nested_entry_folder_is_kept_whatever_form_the_event_uses() {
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
        let handled = handle_event(event, Arc::new(RulesCell::new(rules))).await;
        assert_eq!(handled, Handled::Unchanged { failed: false });
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![nested.file_name().unwrap().to_os_string()]);
    }
}
