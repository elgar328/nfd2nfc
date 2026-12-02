use crossterm::event::KeyCode;
use ratatui::layout::Position;

use crate::tui::component::{Action, ScrollDirection, SharedState};
use crate::tui::dir_browser::{SelectionKind, UnicodeForm};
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

pub fn handle_mouse_click(state: &mut BrowserState, x: u16, y: u16) -> Option<Action> {
    state.clicked = None;
    if let Some(idx) = state.dir_browser.clicked_index(Position { x, y }) {
        state.dir_browser.list_state.select(Some(idx));
        state.clicked = state.dir_browser.entries.get(idx).map(|e| e.path.clone());
    }
    None
}

/// Open the entry the first click selected (a double-click is two clicks at the
/// same place, so the first one was a single click).
pub fn handle_double_click(state: &mut BrowserState, _x: u16, _y: u16) -> Option<Action> {
    let clicked = state.clicked.take()?;
    let entry = state
        .dir_browser
        .selected_entry()
        .filter(|e| e.path == clicked)?;
    if entry.is_parent {
        state.dir_browser.go_parent();
    } else if entry.is_dir {
        let path = entry.path.clone();
        state.dir_browser.enter_directory(&path);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::events::MouseState;
    use crate::tui::component::TabComponent;
    use crate::tui::tabs::Tab;
    use ratatui::{Terminal, backend::TestBackend};

    pub(crate) fn shared() -> SharedState {
        SharedState {
            watcher_running: false,
            watcher_waiting: false,
            watcher_stream_down: false,
            async_op_pending: false,
            pending_operation: None,
            current_tab: Tab::Browser,
        }
    }

    pub(crate) fn draw(state: &mut BrowserState, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut mouse = MouseState::default();
        terminal
            .draw(|f| state.render(f, f.area(), &shared(), &mut mouse))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn clicks_hit_the_drawn_rows() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["alpha", "beta"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let mut state = BrowserState::new();
        state.dir_browser.enter_directory(dir.path());
        draw(&mut state, 80, 24);
        let rows = state.dir_browser.list_rows;

        // The box border is not a row.
        handle_mouse_click(&mut state, rows.x - 1, rows.y + 1);
        assert_eq!(state.dir_browser.list_state.selected(), Some(0));
        // Row 0 is "..", row 1 the first folder.
        handle_mouse_click(&mut state, rows.x + 2, rows.y + 1);
        let name = state.dir_browser.selected_entry().map(|e| e.name.clone());
        assert_eq!(name.as_deref(), Some("alpha"));
    }

    #[test]
    fn double_click_opens_the_entry_the_first_click_selected() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("p");
        let child = parent.join("x".repeat(20));
        std::fs::create_dir_all(&child).unwrap();
        let mut state = BrowserState::new();
        state.dir_browser.enter_directory(&parent);
        // Just wide enough for the folder's path on one line (box borders and the
        // tab's border take 4 columns); the child's path then needs two.
        let len = state.dir_browser.current_dir.display().to_string().len() as u16;
        let width = len + 6;
        draw(&mut state, width, 24);
        let rows = state.dir_browser.list_rows;
        let (x, y) = (rows.x + 2, rows.y + 1);

        handle_mouse_click(&mut state, x, y);
        draw(&mut state, width, 24);
        assert!(
            state.dir_browser.list_rows.y > rows.y,
            "the list moved down"
        );
        handle_double_click(&mut state, x, y);
        assert_eq!(state.dir_browser.current_dir, child.canonicalize().unwrap());
    }
}
