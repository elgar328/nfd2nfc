use std::path::PathBuf;

use crossterm::event::KeyCode;
use ratatui::layout::Position;

use crate::tui::component::{Action, ScrollDirection};
use crate::tui::dir_browser::SelectionKind;
use crate::tui::tabs::config::modal::state::AddModalState;
use crate::tui::text_util;
use nfd2nfc_core::config::PathAction;

/// Result from modal key handling that needs to be applied to ConfigState by the caller
pub struct ModalAddResult {
    pub path: PathBuf,
    pub action: PathAction,
}

/// Returns (Option<Action>, Option<ModalAddResult>)
/// The caller is responsible for applying ModalAddResult to ConfigState.
pub fn handle_modal_key(
    modal: &mut AddModalState,
    key: KeyCode,
) -> (Option<Action>, Option<ModalAddResult>) {
    match key {
        KeyCode::Esc => {
            modal.show = false;
            (None, None)
        }
        KeyCode::Up | KeyCode::Char('k') => {
            modal.browser.select_previous_dir();
            (None, None)
        }
        KeyCode::Down | KeyCode::Char('j') => {
            modal.browser.select_next_dir();
            (None, None)
        }
        KeyCode::Left | KeyCode::Char('h') | KeyCode::Backspace => {
            modal.browser.go_parent();
            (None, None)
        }
        KeyCode::Right | KeyCode::Char('l') => {
            modal.browser.try_enter_selected();
            (None, None)
        }
        KeyCode::Enter => {
            if modal.browser.selection_kind() == SelectionKind::Parent {
                return (None, None);
            }
            let path = modal
                .browser
                .selected_entry()
                .map(|e| e.path.clone())
                .unwrap_or_else(|| modal.browser.current_dir.clone());
            let action = modal.action;
            modal.show = false;
            (
                Some(Action::ShowToast {
                    message: "Path added".to_string(),
                    is_error: false,
                }),
                Some(ModalAddResult { path, action }),
            )
        }
        KeyCode::Char('t') => {
            if modal.browser.selection_kind() == SelectionKind::Parent {
                return (None, None);
            }
            modal.action = modal.action.cycle();
            (None, None)
        }
        KeyCode::Char('.') => {
            modal.browser.toggle_hidden();
            (None, None)
        }
        _ => (None, None),
    }
}

pub fn handle_modal_scroll(
    modal: &mut AddModalState,
    direction: ScrollDirection,
) -> Option<Action> {
    match direction {
        ScrollDirection::Up => modal.browser.select_previous_dir(),
        ScrollDirection::Down => modal.browser.select_next_dir(),
    }
    None
}

/// Resolve a click to an entry index in the modal browser (its list shows folders only).
fn resolve_click_index(modal: &AddModalState, x: u16, y: u16) -> Option<usize> {
    let dir_entries = modal.browser.dir_indices();
    let clicked = text_util::clicked_list_index(
        Position { x, y },
        modal.browser.list_rows,
        modal.browser.render_offset,
        dir_entries.len(),
    )?;
    dir_entries.get(clicked).copied()
}

pub fn handle_modal_mouse_click(modal: &mut AddModalState, x: u16, y: u16) -> Option<Action> {
    if let Some(index) = resolve_click_index(modal, x, y) {
        modal.browser.list_state.select(Some(index));
    }
    None
}

pub fn handle_modal_double_click(modal: &mut AddModalState, x: u16, y: u16) -> Option<Action> {
    if let Some(index) = resolve_click_index(modal, x, y)
        && let Some(entry) = modal.browser.entries.get(index)
    {
        if entry.is_parent {
            modal.browser.go_parent();
        } else if entry.is_dir {
            let path = entry.path.clone();
            modal.browser.enter_directory(&path);
        }
    }
    None
}
