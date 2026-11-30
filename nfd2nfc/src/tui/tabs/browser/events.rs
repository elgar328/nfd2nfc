use crossterm::event::KeyCode;

use crate::tui::component::{Action, ScrollDirection, SharedState};
use crate::tui::dir_browser::{SelectionKind, UnicodeForm};
use crate::tui::tabs::browser::render::browser_list_y_range;
use crate::tui::tabs::browser::state::{BrowserAction, BrowserMode, BrowserState};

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

            // Auto-determine action for files or directories in NameOnly mode
            if let Some(entry) = state.dir_browser.selected_entry() {
                let needs_auto_action = !entry.is_dir || state.mode == BrowserMode::NameOnly;

                if needs_auto_action {
                    match entry.form {
                        UnicodeForm::NFD => {
                            state.action = BrowserAction::Convert;
                        }
                        UnicodeForm::NFC => {
                            state.action = BrowserAction::Reverse;
                        }
                        UnicodeForm::ASCII | UnicodeForm::Mixed => {
                            return None;
                        }
                    }
                }
            }
            match state.convert_selected() {
                Ok((protected, not_downloaded)) => {
                    let mut notes = Vec::new();
                    if protected > 0 {
                        notes.push(format!("{protected} protected items skipped"));
                    }
                    if not_downloaded > 0 {
                        notes.push(format!("{not_downloaded} folders not downloaded skipped"));
                    }
                    Some(Action::ShowToast {
                        message: if notes.is_empty() {
                            "Conversion completed".to_string()
                        } else {
                            format!("Conversion completed ({})", notes.join(", "))
                        },
                        is_error: false,
                    })
                }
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
