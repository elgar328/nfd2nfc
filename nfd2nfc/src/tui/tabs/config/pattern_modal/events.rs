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
            if modal.validation(config).is_err() {
                return (None, None);
            }
            let value = modal.input.value().trim().to_string();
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
