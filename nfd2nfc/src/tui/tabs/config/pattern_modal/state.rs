use nfd2nfc_core::config::Config;
use nfd2nfc_core::protect::{PatternKind, PatternStatus, ProtectPattern, validate_pattern};

use crate::tui::text_input::TextInput;

/// Editor for adding or editing a protect pattern.
#[derive(Debug, Default)]
pub struct PatternModalState {
    pub show: bool,
    pub input: TextInput,
    /// Index of the pattern being edited, or None when adding.
    pub editing: Option<usize>,
    /// The last validation and the input it was made for: drawing does not resolve a
    /// path pattern again every frame. The config does not change while the modal is
    /// open (it is not reloaded or refreshed then).
    checked: Option<(String, Result<PatternKind, String>)>,
}

impl PatternModalState {
    pub fn open_add(&mut self) {
        self.input = TextInput::new("");
        self.editing = None;
        self.checked = None;
        self.show = true;
    }

    pub fn open_edit(&mut self, idx: usize, raw: &str) {
        self.input = TextInput::new(raw);
        self.editing = Some(idx);
        self.checked = None;
        self.show = true;
    }

    pub fn close(&mut self) {
        self.show = false;
        self.checked = None;
    }

    /// The current input's validation, made again only when the input changed.
    pub fn validation(&mut self, config: &Config) -> Result<PatternKind, String> {
        let value = self.input.value();
        if let Some((checked, result)) = &self.checked
            && checked == value
        {
            return result.clone();
        }
        let result = Self::validate(value, self.editing, config);
        self.checked = Some((value.to_string(), result.clone()));
        result
    }

    /// Validate again now (at Enter: the file system may have changed meanwhile).
    pub fn validate_now(&mut self, config: &Config) -> Result<PatternKind, String> {
        self.checked = None;
        self.validation(config)
    }

    /// Validate `value` against the syntax rules and the existing list (other than
    /// the pattern being edited).
    fn validate(
        value: &str,
        editing: Option<usize>,
        config: &Config,
    ) -> Result<PatternKind, String> {
        let kind = validate_pattern(value).map_err(|e| e.to_string())?;
        // A path that leads to the root folder ("/Users/..") shows only once resolved.
        if let PatternStatus::Invalid(e) = ProtectPattern::new(value).status {
            return Err(e.to_string());
        }
        if config.find_pattern(value, editing).is_some() {
            return Err("Already in the list".to_string());
        }
        Ok(kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_leading_to_the_root_folder_is_refused() {
        let config = Config::default();
        let mut modal = PatternModalState::default();
        modal.open_add();
        modal.input = TextInput::new("/Users/..");
        assert_eq!(
            modal.validation(&config),
            Err("Cannot protect the root folder".to_string())
        );
        modal.input = TextInput::new("/Users");
        assert_eq!(modal.validation(&config), Ok(PatternKind::Path));
    }

    #[test]
    fn validation_is_made_again_only_for_a_new_input() {
        use crossterm::event::KeyCode;
        let mut modal = PatternModalState::default();
        modal.open_add();
        modal.input = TextInput::new("*.x");
        let empty = Config {
            paths: vec![],
            protect: vec![],
        };
        assert_eq!(modal.validation(&empty), Ok(PatternKind::Name));
        // The list changed but the input did not: the last result is kept.
        let listed = Config {
            paths: vec![],
            protect: vec![ProtectPattern::new("*.x")],
        };
        assert_eq!(modal.validation(&listed), Ok(PatternKind::Name));
        // Enter checks again.
        assert_eq!(
            modal.validate_now(&listed),
            Err("Already in the list".to_string())
        );
        // A new input is checked again.
        modal.input.handle_key(KeyCode::Char('y'));
        assert_eq!(modal.validation(&listed), Ok(PatternKind::Name));
        modal.input.handle_key(KeyCode::Backspace);
        assert_eq!(
            modal.validation(&listed),
            Err("Already in the list".to_string())
        );
    }
}
