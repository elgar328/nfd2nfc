use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use nfd2nfc_core::config::{ConfigError, load_protect_rules_from};
use nfd2nfc_core::constants::CONFIG_PATH;
use nfd2nfc_core::file_stamp::FileStamp;
use nfd2nfc_core::normalizer::{
    ConversionError, NormalizationTarget, normalize_directory, normalize_single_file,
};
use nfd2nfc_core::protect::ProtectRules;
use nfd2nfc_core::utils::{abbreviate_home_path, count};

use crate::tui::dir_browser::{DirBrowser, UnicodeForm};
use crate::tui::terminal;
use crate::tui::text_util;
use crate::tui::tick_timer::TickTimer;
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserAction {
    Convert, // NFD -> NFC
    Reverse, // NFC -> NFD
}

impl BrowserAction {
    pub fn toggle(&self) -> Self {
        match self {
            BrowserAction::Convert => BrowserAction::Reverse,
            BrowserAction::Reverse => BrowserAction::Convert,
        }
    }

    pub fn to_target(self) -> NormalizationTarget {
        match self {
            BrowserAction::Convert => NormalizationTarget::NFC,
            BrowserAction::Reverse => NormalizationTarget::NFD,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserMode {
    Recursive,
    TopLevel,
    NameOnly,
}

impl BrowserMode {
    pub fn cycle(&self) -> Self {
        match self {
            BrowserMode::NameOnly => BrowserMode::TopLevel,
            BrowserMode::TopLevel => BrowserMode::Recursive,
            BrowserMode::Recursive => BrowserMode::NameOnly,
        }
    }

    /// For folders whose name has nothing to convert: skip NameOnly (TopLevel ↔ Recursive)
    pub fn cycle_skip_name_only(&self) -> Self {
        match self {
            BrowserMode::NameOnly => BrowserMode::TopLevel,
            BrowserMode::TopLevel => BrowserMode::Recursive,
            BrowserMode::Recursive => BrowserMode::TopLevel,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            BrowserMode::Recursive => "Recursive",
            BrowserMode::TopLevel => "Top level only",
            BrowserMode::NameOnly => "Name only",
        }
    }
}

pub struct BrowserState {
    pub dir_browser: DirBrowser,
    pub action: BrowserAction,
    pub mode: BrowserMode,
    /// Skip items matching protect patterns in folder conversions. Not persisted.
    pub protect: bool,
    /// The saved protect patterns, or why a folder conversion with Protect on is
    /// refused (the config cannot be read, so the user's own patterns are unknown).
    pub rules: Result<ProtectRules, String>,
    /// The config file the rules are read from.
    pub config_path: PathBuf,
    /// The config file's stamp when the rules were read.
    rules_stamp: Option<FileStamp>,
    /// How often the config file is looked at while the tab is shown.
    rules_timer: TickTimer,
    /// Whether the Browser tab was active on the previous tick.
    pub was_active: bool,
    /// The conversion running in the background, if any.
    pub converting: Option<ConvertJob>,
}

/// A conversion running on a worker thread.
pub struct ConvertJob {
    /// Name of the item being converted, as shown.
    pub name: String,
    /// The folder shown when it started; error paths are shown relative to it.
    base: PathBuf,
    pub started: Instant,
    rx: Receiver<Result<ConvertSummary, String>>,
}

/// Everything a conversion needs, taken when it starts: changing the settings or
/// the selection meanwhile does not affect it.
pub struct ConversionRequest {
    pub path: PathBuf,
    pub mode: BrowserMode,
    pub target: NormalizationTarget,
    /// The protect rules, or none while Protect is off.
    pub rules: ProtectRules,
}

/// How often the config file is looked at for changed protect patterns.
const RULES_CHECK_INTERVAL: Duration = Duration::from_millis(500);

impl std::fmt::Debug for BrowserState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserState")
            .field("dir_browser", &self.dir_browser)
            .field("action", &self.action)
            .field("mode", &self.mode)
            .field("protect", &self.protect)
            .finish()
    }
}

impl BrowserState {
    pub fn new() -> Self {
        let mut state = Self {
            dir_browser: DirBrowser::new(),
            action: BrowserAction::Convert,
            mode: BrowserMode::NameOnly,
            protect: true,
            rules: Ok(ProtectRules::empty()),
            config_path: CONFIG_PATH.clone(),
            rules_stamp: None,
            rules_timer: TickTimer::new(RULES_CHECK_INTERVAL),
            was_active: false,
            converting: None,
        };
        state.reload_rules();
        state
    }

    /// Reload protect patterns from the saved config.
    pub fn reload_rules(&mut self) {
        // Taken before reading, so that a change during the read is seen next time.
        self.rules_stamp = FileStamp::of(&self.config_path);
        self.rules = load_rules(&self.config_path);
    }

    /// Reload protect patterns if the config file changed since they were read.
    pub fn reload_rules_if_changed(&mut self) {
        if FileStamp::of(&self.config_path) != self.rules_stamp {
            self.reload_rules();
        }
    }

    /// While the tab is shown: keep the protect notice in step with the saved
    /// config (checked every `RULES_CHECK_INTERVAL`).
    pub fn tick_rules(&mut self) {
        if self.rules_timer.ready() {
            self.reload_rules_if_changed();
        }
    }

    /// Protection applies to folder conversions (Top level only / Recursive).
    pub fn protect_applicable(&self) -> bool {
        self.dir_browser.selection_kind().is_dir() && self.mode != BrowserMode::NameOnly
    }

    pub fn toggle_protect(&mut self) {
        if self.protect_applicable() {
            self.protect = !self.protect;
        }
    }

    /// Warning shown above the options, `width` columns wide: (message, is_danger).
    /// A protected pattern is cut to fit; protection is said to be bypassed only when
    /// Enter would convert something.
    pub fn protect_notice(&self, width: usize) -> Option<(String, bool)> {
        if !self.protect && self.protect_applicable() {
            return Some((
                "⚠ Protect off: protected items will be renamed. Apps may break.".to_string(),
                true,
            ));
        }
        // Without the saved patterns nothing can be told about protected items (in
        // Name only mode, where protection does not apply, nothing is shown).
        let rules = match &self.rules {
            Ok(rules) => rules,
            Err(_) if self.protect_applicable() => {
                return Some((
                    "⚠ Protect patterns unavailable: the config cannot be read".to_string(),
                    true,
                ));
            }
            Err(_) => return None,
        };
        let bypass = if self.current_action().is_some() {
            ": conversion bypasses protection"
        } else {
            ""
        };
        let notice = |before: &str, after: &str, pattern: &str| {
            let room = width
                .saturating_sub(before.width() + after.width() + bypass.width())
                .max(1);
            let pattern = text_util::ellipsize_end(pattern, room);
            format!("{before}{pattern}{after}{bypass}")
        };
        let root = Path::new("/");
        if let Some(pattern) = rules.check(root, &self.dir_browser.current_dir) {
            return Some((notice("⚠ Inside protected \"", "\"", pattern), false));
        }
        let entry = self.dir_browser.selected_entry().filter(|e| !e.is_parent)?;
        let pattern = rules.check(root, &entry.path)?;
        Some((notice("⚠ Protected item (\"", "\")", pattern), false))
    }

    /// The action Enter takes on the selection, and whether `t` may change it: a
    /// folder conversion uses the Action setting; a file, or a folder in Name only
    /// mode, follows its name's form (see [`name_action`]). None when nothing can
    /// be converted.
    pub fn current_action(&self) -> Option<(BrowserAction, bool)> {
        let entry = self.dir_browser.selected_entry().filter(|e| !e.is_parent)?;
        if entry.is_dir && self.mode != BrowserMode::NameOnly {
            return Some((self.action, true));
        }
        name_action(entry.form).map(|a| (a, false))
    }

    pub fn toggle_action(&mut self) {
        self.action = self.action.toggle();
    }

    pub fn cycle_mode(&mut self) {
        self.mode = self.mode.cycle();
    }

    /// Auto-switch from NameOnly to TopLevel when a folder whose name is the same in
    /// NFC and NFD is selected (its name cannot be converted).
    pub fn auto_adjust_mode(&mut self) {
        if let Some(entry) = self.dir_browser.selected_entry()
            && entry.is_dir
            && self.mode == BrowserMode::NameOnly
            && entry.form == UnicodeForm::Invariant
        {
            self.mode = BrowserMode::TopLevel;
        }
    }

    /// Start converting the selected item with `action` on a worker thread; its
    /// result is picked up by `poll_conversion`.
    pub fn start_conversion(&mut self, action: BrowserAction) -> Result<(), String> {
        if self.converting.is_some() {
            return Err("A conversion is still running".to_string());
        }
        let (path, name, is_dir) = self
            .dir_browser
            .selected_entry()
            .map(|e| (e.path.clone(), e.name.clone(), e.is_dir))
            .ok_or_else(|| "Conversion failed: no item selected".to_string())?;
        // By the kind shown: an item that became a folder since is not walked.
        let mode = if is_dir {
            self.mode
        } else {
            BrowserMode::NameOnly
        };
        let rules = if mode == BrowserMode::NameOnly || !self.protect {
            ProtectRules::empty()
        } else {
            // Read again: the config may have been fixed or changed meanwhile.
            self.reload_rules();
            self.rules.clone()?
        };
        let request = ConversionRequest {
            path,
            mode,
            target: action.to_target(),
            rules,
        };
        let (tx, rx) = mpsc::channel();
        terminal::spawn_worker(terminal::CONVERSION_THREAD, move || {
            let _ = tx.send(run_conversion(&request));
        });
        self.converting = Some(ConvertJob {
            name,
            base: self.dir_browser.current_dir.clone(),
            started: Instant::now(),
            rx,
        });
        Ok(())
    }

    /// The finished conversion's message for a toast, (message, is_error). The list
    /// is read again (the selection follows the item by its NFC name).
    pub fn poll_conversion(&mut self) -> Option<(String, bool)> {
        let job = self.converting.as_ref()?;
        let result = match job.rx.try_recv() {
            Ok(result) => result.map_err(|e| format!("Conversion failed: {e}")),
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err(format!(
                "The conversion ended unexpectedly{}",
                terminal::worker_panic_note(terminal::CONVERSION_THREAD)
            )),
        };
        let job = self.converting.take()?;
        self.dir_browser.refresh();
        self.auto_adjust_mode();
        Some(match result {
            Ok(summary) => summary_message(&summary, &job.base),
            Err(message) => (message, true),
        })
    }
}

/// The action for converting an item's own name, from its form: an NFD or mixed
/// name becomes NFC (as the watcher and `nfd2nfc convert` do), an NFC name NFD.
/// None for a name that is the same in both forms.
pub fn name_action(form: UnicodeForm) -> Option<BrowserAction> {
    match form {
        UnicodeForm::NFD | UnicodeForm::Mixed => Some(BrowserAction::Convert),
        UnicodeForm::NFC => Some(BrowserAction::Reverse),
        UnicodeForm::Invariant => None,
    }
}

/// The saved protect rules (the defaults if there is no config file), or the message
/// refusing a folder conversion with Protect on.
fn load_rules(path: &Path) -> Result<ProtectRules, String> {
    load_protect_rules_from(path).map_err(|e| {
        let hint = match e {
            ConfigError::TooNew(_) => "Upgrade nfd2nfc",
            _ => "Fix the config file",
        };
        format!("{}. {hint}, or press p to turn Protect off.", e.describe())
    })
}

/// Run a conversion (on a worker thread).
pub fn run_conversion(request: &ConversionRequest) -> Result<ConvertSummary, String> {
    let path = &request.path;
    // The mode was chosen by the kind shown (`start_conversion`): a folder that was
    // replaced by a file fails as not a directory rather than being renamed.
    if request.mode == BrowserMode::NameOnly {
        let result = normalize_single_file(path, request.target).map_err(|e| e.to_string())?;
        return Ok(ConvertSummary {
            converted: usize::from(result.is_some()),
            ..ConvertSummary::default()
        });
    }
    let recursive = request.mode == BrowserMode::Recursive;
    let result = normalize_directory(path, recursive, request.target, &request.rules, false)
        .map_err(|e| e.to_string())?;
    Ok(ConvertSummary {
        converted: result.converted.len(),
        errors: result.errors,
        protected: result.skipped.len(),
        not_downloaded: result.not_downloaded.len(),
    })
}

/// The toast after a conversion, (message, is_error): counts, the first error (its
/// path relative to `base` where possible), and what was skipped.
fn summary_message(summary: &ConvertSummary, base: &Path) -> (String, bool) {
    let mut notes = Vec::new();
    if summary.protected > 0 {
        notes.push(format!(
            "{} skipped",
            count(summary.protected, "protected item")
        ));
    }
    if summary.not_downloaded > 0 {
        notes.push(format!(
            "{} skipped as not downloaded",
            count(summary.not_downloaded, "folder")
        ));
    }
    let notes = if notes.is_empty() {
        String::new()
    } else {
        format!(" ({})", notes.join(", "))
    };
    if let Some(first) = summary.errors.first() {
        let path = first
            .path
            .strip_prefix(base)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| abbreviate_home_path(&first.path));
        return (
            format!(
                "Converted {}, {} failed{notes}: {path} — {}",
                summary.converted,
                summary.errors.len(),
                first.error
            ),
            true,
        );
    }
    let message = if summary.converted == 0 {
        format!("Nothing to convert{notes}")
    } else {
        format!("Converted {}{notes}", summary.converted)
    };
    (message, false)
}

/// What a Browser conversion did.
#[derive(Debug, Default)]
pub struct ConvertSummary {
    pub converted: usize,
    pub errors: Vec<ConversionError>,
    /// Items skipped by protect patterns.
    pub protected: usize,
    /// Folders left alone because their contents are not downloaded.
    pub not_downloaded: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(path: PathBuf, mode: BrowserMode) -> ConversionRequest {
        ConversionRequest {
            path,
            mode,
            target: NormalizationTarget::NFC,
            rules: ProtectRules::empty(),
        }
    }

    #[test]
    fn the_protect_notice_fits_and_shows_the_pattern_composed() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("가".repeat(30));
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("\u{1100}\u{1161}.txt"), "").unwrap();
        // A name pattern in NFD: names are compared in one form.
        let config = dir.path().join("config.toml");
        let pattern = "\u{1100}\u{1161}".repeat(30);
        std::fs::write(&config, format!("protect_patterns = [\"{pattern}\"]\n")).unwrap();
        let mut state = BrowserState::new();
        state.config_path = config;
        state.reload_rules();
        state.dir_browser.enter_directory(&folder);

        // ".." selected: nothing to convert, so nothing is bypassed.
        let (notice, _) = state.protect_notice(60).unwrap();
        assert!(!notice.contains("bypasses"), "{notice}");
        assert!(!notice.contains('\u{1100}'), "{notice}");
        assert!(notice.width() <= 60, "{notice}");
        assert!(notice.contains("가…\""), "{notice}");

        let idx = state
            .dir_browser
            .entries
            .iter()
            .position(|e| e.name == "\u{1100}\u{1161}.txt");
        state.dir_browser.list_state.select(idx);
        let (notice, _) = state.protect_notice(60).unwrap();
        assert!(
            notice.ends_with(": conversion bypasses protection"),
            "{notice}"
        );
        assert!(notice.width() <= 60, "{notice}");
        assert!(notice.contains("가가…\""), "{notice}");
    }

    #[test]
    fn a_conversion_that_ended_without_a_result_says_so() {
        let _lock = terminal::WORKER_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let mut state = BrowserState::new();
        state.dir_browser.enter_directory(dir.path());
        let (tx, rx) = mpsc::channel();
        drop(tx);
        state.converting = Some(ConvertJob {
            name: "x".to_string(),
            base: PathBuf::new(),
            started: Instant::now(),
            rx,
        });
        assert_eq!(
            state.poll_conversion(),
            Some(("The conversion ended unexpectedly".to_string(), true))
        );
    }

    #[test]
    fn a_failed_conversion_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = BrowserState::new();
        state.dir_browser.enter_directory(dir.path());
        let (tx, rx) = mpsc::channel();
        tx.send(Err("x".to_string())).unwrap();
        state.converting = Some(ConvertJob {
            name: "x".to_string(),
            base: PathBuf::new(),
            started: Instant::now(),
            rx,
        });
        assert_eq!(
            state.poll_conversion(),
            Some(("Conversion failed: x".to_string(), true))
        );
    }

    #[test]
    fn protect_rules_follow_the_config_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = BrowserState::new();
        state.config_path = dir.path().join("config.toml");
        std::fs::write(&state.config_path, "protect_patterns = []\n").unwrap();
        state.reload_rules();
        assert!(state.rules.is_ok());
        std::fs::write(&state.config_path, "not valid toml [").unwrap();
        state.reload_rules_if_changed();
        assert!(state.rules.is_err());
        std::fs::write(&state.config_path, "protect_patterns = [\"*.x\"]\n").unwrap();
        state.reload_rules_if_changed();
        assert!(state.rules.is_ok());
    }

    #[test]
    fn the_mode_taken_at_the_start_decides() {
        let dir = tempfile::tempdir().unwrap();
        // Shown as a file, now a folder: only its own name is looked at.
        let folder = dir.path().join("x");
        std::fs::create_dir(&folder).unwrap();
        let nfd = folder.join("\u{1100}\u{1161}.txt");
        std::fs::write(&nfd, "").unwrap();
        let summary = run_conversion(&request(folder, BrowserMode::NameOnly)).unwrap();
        assert_eq!(summary.converted, 0);
        assert!(nfd.exists());

        // Shown as a folder, now a file: not converted.
        let file = dir.path().join("f");
        std::fs::write(&file, "").unwrap();
        let err = run_conversion(&request(file, BrowserMode::TopLevel)).unwrap_err();
        assert!(err.contains("Not a directory"), "{err}");
    }
}
