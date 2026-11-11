use nfd2nfc_core::config::Config;
use nfd2nfc_core::protect::{PatternKind, validate_pattern};

use crate::tui::text_input::TextInput;

/// Editor for adding or editing a protect pattern.
#[derive(Debug, Default)]
pub struct PatternModalState {
    pub show: bool,
    pub input: TextInput,
    /// Index of the pattern being edited, or None when adding.
    pub editing: Option<usize>,
}

impl PatternModalState {
    pub fn open_add(&mut self) {
        self.input = TextInput::new("");
        self.editing = None;
        self.show = true;
    }

    pub fn open_edit(&mut self, idx: usize, raw: &str) {
        self.input = TextInput::new(raw);
        self.editing = Some(idx);
        self.show = true;
    }

    pub fn close(&mut self) {
        self.show = false;
    }

    /// Validate the current input against the syntax rules and the existing list.
    pub fn validation(&self, config: &Config) -> Result<PatternKind, String> {
        let value = self.input.value();
        let kind = validate_pattern(value).map_err(|e| e.to_string())?;
        if config.find_pattern(value, self.editing).is_some() {
            return Err("Already in the list".to_string());
        }
        Ok(kind)
    }
}
