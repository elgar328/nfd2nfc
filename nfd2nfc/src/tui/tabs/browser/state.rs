use std::path::{Path, PathBuf};

use nfd2nfc_core::config::load_config;
use nfd2nfc_core::normalizer::{
    ConversionError, NormalizationTarget, normalize_directory, normalize_single_file,
};
use nfd2nfc_core::protect::ProtectRules;

use crate::tui::dir_browser::{DirBrowser, UnicodeForm};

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

    /// For ASCII folders: skip NameOnly (TopLevel ↔ Recursive)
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
    pub rules: ProtectRules,
    /// Whether the Browser tab was active on the previous tick.
    pub was_active: bool,
    /// The entry the last single click selected. A double-click opens this one: the
    /// list may have moved under the pointer since (the path box grows with a long
    /// path).
    pub clicked: Option<PathBuf>,
}

/// Maximum characters of a pattern shown in a notice line.
const NOTICE_PATTERN_MAX: usize = 24;

fn shorten(s: &str) -> String {
    if s.chars().count() <= NOTICE_PATTERN_MAX {
        s.to_string()
    } else {
        let head: String = s.chars().take(NOTICE_PATTERN_MAX - 1).collect();
        format!("{}…", head)
    }
}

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
        Self {
            dir_browser: DirBrowser::new(),
            action: BrowserAction::Convert,
            mode: BrowserMode::NameOnly,
            protect: true,
            rules: load_config().0.protect_rules(),
            was_active: false,
            clicked: None,
        }
    }

    /// Reload protect patterns from the saved config.
    pub fn reload_rules(&mut self) {
        self.rules = load_config().0.protect_rules();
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

    /// Warning shown above the options: (message, is_danger).
    pub fn protect_notice(&self) -> Option<(String, bool)> {
        if !self.protect && self.protect_applicable() {
            return Some((
                "⚠ Protect off: protected items will be renamed. Apps may break.".to_string(),
                true,
            ));
        }
        let root = Path::new("/");
        if let Some(pattern) = self.rules.check(root, &self.dir_browser.current_dir) {
            return Some((
                format!(
                    "⚠ Inside protected \"{}\": conversion bypasses it",
                    shorten(pattern)
                ),
                false,
            ));
        }
        let entry = self.dir_browser.selected_entry().filter(|e| !e.is_parent)?;
        let pattern = self.rules.check(root, &entry.path)?;
        Some((
            format!(
                "⚠ Protected item (\"{}\"): conversion bypasses it",
                shorten(pattern)
            ),
            false,
        ))
    }

    pub fn toggle_action(&mut self) {
        self.action = self.action.toggle();
    }

    pub fn cycle_mode(&mut self) {
        self.mode = self.mode.cycle();
    }

    /// Auto-switch from NameOnly to TopLevel when an ASCII/Mixed folder is selected.
    pub fn auto_adjust_mode(&mut self) {
        if let Some(entry) = self.dir_browser.selected_entry()
            && entry.is_dir
            && self.mode == BrowserMode::NameOnly
            && matches!(entry.form, UnicodeForm::ASCII | UnicodeForm::Mixed)
        {
            self.mode = BrowserMode::TopLevel;
        }
    }

    /// Convert the selected item with `action`. The list is read again afterwards
    /// (the selection follows the item by its NFC name).
    pub fn convert_selected(&mut self, action: BrowserAction) -> Result<ConvertSummary, String> {
        let entry = match self.dir_browser.selected_entry().cloned() {
            Some(e) => e,
            None => return Err("No item selected".to_string()),
        };

        let target = action.to_target();
        let path = &entry.path;

        let summary = if self.mode == BrowserMode::NameOnly || !path.is_dir() {
            let result = normalize_single_file(path, target).map_err(|e| e.to_string())?;
            ConvertSummary {
                converted: usize::from(result.is_some()),
                ..ConvertSummary::default()
            }
        } else {
            let recursive = self.mode == BrowserMode::Recursive;
            let empty = ProtectRules::empty();
            let rules = if self.protect { &self.rules } else { &empty };
            let result = normalize_directory(path, recursive, target, rules, false)
                .map_err(|e| e.to_string())?;
            ConvertSummary {
                converted: result.converted.len(),
                errors: result.errors,
                protected: result.skipped.len(),
                not_downloaded: result.not_downloaded.len(),
            }
        };

        self.dir_browser.refresh();
        Ok(summary)
    }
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
