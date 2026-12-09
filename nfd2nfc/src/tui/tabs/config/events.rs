use crossterm::event::KeyCode;
use ratatui::layout::Position;

use crate::tui::component::{Action, ScrollDirection, SharedState};
use crate::tui::tabs::config::modal::events as modal_events;
use crate::tui::tabs::config::modal::events::{
    handle_modal_double_click, handle_modal_mouse_click, handle_modal_scroll,
};
use crate::tui::tabs::config::pattern_modal::events::{
    PatternModalResult, handle_pattern_modal_key,
};
use crate::tui::tabs::config::state::{ConfigState, ConfigView};
use crate::tui::text_util;

pub fn handle_key(state: &mut ConfigState, key: KeyCode, _shared: &SharedState) -> Option<Action> {
    if state.pattern_modal.show {
        let (action, result) =
            handle_pattern_modal_key(&mut state.pattern_modal, &state.config, key);
        match result {
            Some(PatternModalResult::Add(raw)) => state.add_pattern(&raw),
            Some(PatternModalResult::Edit(i, raw)) => state.edit_pattern(i, &raw),
            None => {}
        }
        return action.or(Some(Action::Consumed));
    }

    if state.modal.show {
        let (action, add_result) = modal_events::handle_modal_key(&mut state.modal, key);
        if let Some(result) = add_result {
            // A folder already in the list keeps the modal open, to pick another one.
            let (message, is_error) = match state.add_path(result.path, result.action) {
                Ok(()) => {
                    state.modal.show = false;
                    ("Path added".to_string(), false)
                }
                Err(message) => (message, true),
            };
            return Some(Action::ShowToast { message, is_error });
        }
        return action.or(Some(Action::Consumed));
    }

    match key {
        KeyCode::Up | KeyCode::Char('k') => {
            state.select_previous();
            None
        }
        KeyCode::Down | KeyCode::Char('j') => {
            state.select_next();
            None
        }
        KeyCode::Char('w') => {
            state.switch_view(ConfigView::Paths);
            None
        }
        KeyCode::Char('p') => {
            state.switch_view(ConfigView::Protect);
            None
        }
        KeyCode::Char('a') => {
            match state.view {
                ConfigView::Paths => {
                    state.modal.show = true;
                    // Nothing is drawn there yet: no hits until the next render.
                    state.modal.browser.reset_hits();
                    state.modal.browser.refresh();
                }
                ConfigView::Protect => state.pattern_modal.open_add(),
            }
            None
        }
        KeyCode::Char('d') | KeyCode::Delete => {
            state.delete_selected();
            None
        }
        KeyCode::Char('t') if state.view == ConfigView::Paths => {
            state.cycle_action();
            None
        }
        KeyCode::Char('e') | KeyCode::Enter if state.view == ConfigView::Protect => {
            state.edit_selected_pattern();
            None
        }
        KeyCode::Char('r') if state.view == ConfigView::Protect => {
            state.restore_default_patterns();
            Some(Action::ShowToast {
                message: "Restored default patterns (unsaved)".to_string(),
                is_error: false,
            })
        }
        KeyCode::Char('s') => {
            if state.current_changed() {
                match state.save_current_view() {
                    Ok(label) => Some(Action::ConfigSaved(label)),
                    Err(e) => Some(Action::ShowToast {
                        message: e,
                        is_error: true,
                    }),
                }
            } else {
                None
            }
        }
        KeyCode::Esc => {
            if state.current_changed() {
                Some(Action::CancelConfigChanges)
            } else {
                None
            }
        }
        _ => None,
    }
}

pub fn handle_scroll(state: &mut ConfigState, direction: ScrollDirection) -> Option<Action> {
    if state.pattern_modal.show {
        return None;
    }
    if state.modal.show {
        return handle_modal_scroll(&mut state.modal, direction);
    }
    match direction {
        ScrollDirection::Up => state.select_previous(),
        ScrollDirection::Down => state.select_next(),
    }
    None
}

/// Resolve a click to a row index in the current view's table.
fn clicked_row(state: &mut ConfigState, x: u16, y: u16) -> Option<usize> {
    let rows = state.table_rows;
    let len = state.current_len();
    let offset = state.current_table_state().offset();
    text_util::clicked_list_index(Position { x, y }, rows, offset, len)
}

pub fn handle_mouse_click(state: &mut ConfigState, x: u16, y: u16) -> Option<Action> {
    if state.pattern_modal.show {
        return None;
    }
    if state.modal.show {
        return handle_modal_mouse_click(&mut state.modal, x, y);
    }
    state.clicked_pattern = None;
    if let Some(idx) = clicked_row(state, x, y) {
        state.current_table_state().select(Some(idx));
        if state.view == ConfigView::Protect {
            state.clicked_pattern = state.pattern_key(idx);
        }
    }
    None
}

pub fn handle_double_click(state: &mut ConfigState, x: u16, y: u16) -> Option<Action> {
    if state.pattern_modal.show {
        return None;
    }
    if state.modal.show {
        return handle_modal_double_click(&mut state.modal, x, y);
    }
    // Edit the pattern the first click selected (a double-click is two clicks at
    // the same place, so the first one was a single click), if still selected.
    if let Some(clicked) = state.clicked_pattern.take()
        && state.view == ConfigView::Protect
        && state.protect_table_state.selected().is_some()
        && state.protect_table_state.selected() == state.pattern_index(&clicked)
    {
        state.edit_selected_pattern();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::tabs::Tab;
    use nfd2nfc_core::config::Config;

    fn shared() -> SharedState {
        SharedState {
            watcher_running: false,
            watcher_waiting: false,
            watcher_stream_down: false,
            watcher_not_responding: false,
            pending_operation: None,
            current_tab: Tab::Config,
        }
    }

    #[test]
    fn add_path_stays_open_for_a_folder_already_in_the_list() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("a")).unwrap();
        let mut state = ConfigState::from_config(Config::default());
        let open = |state: &mut ConfigState| {
            state.modal.show = true;
            state.modal.browser.enter_directory(dir.path());
            let idx = state
                .modal
                .browser
                .entries
                .iter()
                .position(|e| e.name == "a");
            state.modal.browser.list_state.select(idx);
        };

        open(&mut state);
        match handle_key(&mut state, KeyCode::Enter, &shared()) {
            Some(Action::ShowToast { message, is_error }) => {
                assert_eq!((message.as_str(), is_error), ("Path added", false));
            }
            _ => panic!("no toast"),
        }
        assert!(!state.modal.show);
        assert_eq!(state.config.paths.len(), 1);

        // The same folder again: an error, and the modal stays to pick another one.
        open(&mut state);
        match handle_key(&mut state, KeyCode::Enter, &shared()) {
            Some(Action::ShowToast { message, is_error }) => {
                assert!(message.starts_with("Path already in the list"), "{message}");
                assert!(is_error);
            }
            _ => panic!("no toast"),
        }
        assert!(state.modal.show);
        assert_eq!(state.config.paths.len(), 1);
    }
}
