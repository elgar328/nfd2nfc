use crossterm::event::KeyCode;

use nfd2nfc_core::config::Config;

use crate::tui::component::Action;
use crate::tui::tabs::config::pattern_modal::state::PatternModalState;

/// Change requested by the pattern modal, applied by the caller.
pub enum PatternModalResult {
    Add(String),
    Edit(usize, String),
}

/// Returns (Option<Action>, Option<PatternModalResult>).
pub fn handle_pattern_modal_key(
    modal: &mut PatternModalState,
    config: &Config,
    key: KeyCode,
) -> (Option<Action>, Option<PatternModalResult>) {
    match key {
        KeyCode::Esc => {
            modal.close();
            (None, None)
        }
        KeyCode::Enter => {
            if modal.validate_now(config).is_err() {
                return (None, None);
            }
            let value = modal.input.value().trim().to_string();
            // Nothing changed: just close (no toast, no "[unsaved]"). Patterns are
            // stored trimmed.
            if let Some(i) = modal.editing
                && config.protect.get(i).is_some_and(|p| p.raw == value)
            {
                modal.close();
                return (None, None);
            }
            let (result, message) = match modal.editing {
                Some(i) => (PatternModalResult::Edit(i, value), "Pattern updated"),
                None => (PatternModalResult::Add(value), "Pattern added"),
            };
            modal.close();
            (
                Some(Action::ShowToast {
                    message: message.to_string(),
                    is_error: false,
                }),
                Some(result),
            )
        }
        other => {
            modal.input.handle_key(other);
            (None, None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::text_input::TextInput;

    #[test]
    fn saving_an_unchanged_pattern_just_closes() {
        let config = Config::default();
        let mut modal = PatternModalState::default();
        modal.open_edit(0, &config.protect[0].raw);
        let (action, result) = handle_pattern_modal_key(&mut modal, &config, KeyCode::Enter);
        assert!(action.is_none() && result.is_none());
        assert!(!modal.show);

        modal.open_edit(0, &config.protect[0].raw);
        modal.input = TextInput::new("*.changed");
        let (action, result) = handle_pattern_modal_key(&mut modal, &config, KeyCode::Enter);
        assert!(action.is_some());
        assert!(matches!(result, Some(PatternModalResult::Edit(0, ref raw)) if raw == "*.changed"));
    }

    #[test]
    fn enter_checks_the_input_again() {
        let empty = Config {
            paths: vec![],
            protect: vec![],
        };
        let mut modal = PatternModalState::default();
        modal.open_add();
        modal.input = TextInput::new("*.x");
        assert!(modal.validation(&empty).is_ok());
        // Now in the list: Enter does not take the result checked before.
        let listed = Config {
            paths: vec![],
            protect: vec![nfd2nfc_core::protect::ProtectPattern::new("*.x")],
        };
        let (action, result) = handle_pattern_modal_key(&mut modal, &listed, KeyCode::Enter);
        assert!(action.is_none() && result.is_none());
        assert!(modal.show);
        assert_eq!(
            modal.validation(&listed),
            Err("Already in the list".to_string())
        );
    }
}
