use crossterm::event::KeyCode;

use crate::tui::component::{Action, ScrollDirection, SharedState};
use crate::tui::dir_browser::{SelectionKind, UnicodeForm};
use crate::tui::tabs::browser::render::browser_list_y_range;
use crate::tui::tabs::browser::state::{BrowserAction, BrowserMode, BrowserState, ConvertSummary};
use nfd2nfc_core::utils::{abbreviate_home_path, count};

pub fn handle_key(state: &mut BrowserState, key: KeyCode, _shared: &SharedState) -> Option<Action> {
    match key {
        KeyCode::Up | KeyCode::Char('k') => {
            state.dir_browser.select_previous();
            None
        }
        KeyCode::Down | KeyCode::Char('j') => {
            state.dir_browser.select_next();
            None
        }
        KeyCode::Left | KeyCode::Char('h') | KeyCode::Backspace => {
            state.dir_browser.go_parent();
            None
        }
        KeyCode::Right | KeyCode::Char('l') => {
            state.dir_browser.try_enter_selected();
            None
        }
        KeyCode::Enter => {
            let kind = state.dir_browser.selection_kind();
            if kind.is_inactive() {
                return None;
            }

            // Files, and folders in NameOnly mode, take the action from their name's
            // form (as shown); the folder action setting is left as it is.
            let mut action = state.action;
            if let Some(entry) = state.dir_browser.selected_entry()
                && (!entry.is_dir || state.mode == BrowserMode::NameOnly)
            {
                action = match entry.form {
                    UnicodeForm::NFD => BrowserAction::Convert,
                    UnicodeForm::NFC => BrowserAction::Reverse,
                    UnicodeForm::ASCII | UnicodeForm::Mixed => return None,
                };
            }
            match state.convert_selected(action) {
                Ok(summary) => Some(summary_toast(state, &summary)),
                Err(e) => Some(Action::ShowToast {
                    message: format!("Conversion failed: {}", e),
                    is_error: true,
                }),
            }
        }
        KeyCode::Char('t') => {
            let kind = state.dir_browser.selection_kind();
            if kind.is_dir() {
                let is_name_only_with_unicode_name =
                    kind == SelectionKind::DirUnicode && state.mode == BrowserMode::NameOnly;
                if !is_name_only_with_unicode_name {
                    state.toggle_action();
                }
            }
            None
        }
        KeyCode::Char('m') => {
            let kind = state.dir_browser.selection_kind();
            if kind.is_dir() {
                if kind == SelectionKind::DirAscii {
                    state.mode = state.mode.cycle_skip_name_only();
                } else {
                    state.cycle_mode();
                }
            }
            None
        }
        KeyCode::Char('p') => {
            state.toggle_protect();
            None
        }
        KeyCode::Char('.') => {
            state.dir_browser.toggle_hidden();
            None
        }
        _ => None,
    }
}

/// The toast after a conversion: counts, the first error, and what was skipped.
fn summary_toast(state: &BrowserState, summary: &ConvertSummary) -> Action {
    let mut notes = Vec::new();
    if summary.protected > 0 {
        notes.push(format!(
            "{} skipped",
            count(summary.protected, "protected item")
        ));
    }
    if summary.not_downloaded > 0 {
        notes.push(format!(
            "{} not downloaded skipped",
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
            .strip_prefix(&state.dir_browser.current_dir)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| abbreviate_home_path(&first.path));
        return Action::ShowToast {
            message: format!(
                "Converted {}, {} failed{notes}: {path} — {}",
                summary.converted,
                summary.errors.len(),
                first.error
            ),
            is_error: true,
        };
    }
    let message = if summary.converted == 0 {
        format!("Nothing to convert{notes}")
    } else {
        format!("Converted {}{notes}", summary.converted)
    };
    Action::ShowToast {
        message,
        is_error: false,
    }
}

pub fn handle_scroll(state: &mut BrowserState, direction: ScrollDirection) -> Option<Action> {
    match direction {
        ScrollDirection::Up => state.dir_browser.select_previous(),
        ScrollDirection::Down => state.dir_browser.select_next(),
    }
    None
}

fn clicked_entry_index(state: &BrowserState, y: u16) -> Option<usize> {
    let (list_start_y, list_end_y) = browser_list_y_range(state.path_height);
    state.dir_browser.clicked_index(y, list_start_y, list_end_y)
}

pub fn handle_mouse_click(state: &mut BrowserState, _x: u16, y: u16) -> Option<Action> {
    if let Some(idx) = clicked_entry_index(state, y) {
        state.dir_browser.list_state.select(Some(idx));
    }
    None
}

pub fn handle_double_click(state: &mut BrowserState, _x: u16, y: u16) -> Option<Action> {
    if let Some(idx) = clicked_entry_index(state, y) {
        let entry = &state.dir_browser.entries[idx];
        if entry.is_parent {
            state.dir_browser.go_parent();
        } else if entry.is_dir {
            let path = entry.path.clone();
            state.dir_browser.enter_directory(&path);
        }
    }
    None
}
