use crossterm::event::KeyCode;
use ratatui::layout::Position;

use crate::tui::component::{Action, ScrollDirection, SharedState};
use crate::tui::tabs::logs::state::LogsState;

pub fn handle_key(state: &mut LogsState, key: KeyCode, _shared: &SharedState) -> Option<Action> {
    // Nothing to scroll yet: the view starts at the end once the logs are read.
    if state.is_loading() {
        return None;
    }
    let visible_height = state.visible_height;

    match key {
        KeyCode::Up | KeyCode::Char('k') => {
            state.scroll_up(1);
            None
        }
        KeyCode::Down | KeyCode::Char('j') => {
            state.scroll_down(1);
            None
        }
        KeyCode::PageUp | KeyCode::Char('u') => {
            state.scroll_up(visible_height.saturating_sub(2));
            None
        }
        KeyCode::PageDown | KeyCode::Char('d') => {
            state.scroll_down(visible_height.saturating_sub(2));
            None
        }
        KeyCode::Char('t') => {
            state.go_to_top();
            None
        }
        KeyCode::Char('b') => {
            state.go_to_bottom();
            None
        }
        _ => None,
    }
}

pub fn handle_scroll(state: &mut LogsState, direction: ScrollDirection) -> Option<Action> {
    if state.is_loading() {
        return None;
    }
    match direction {
        ScrollDirection::Up => state.scroll_up(3),
        ScrollDirection::Down => state.scroll_down(3),
    }
    None
}

pub fn handle_mouse_click(state: &mut LogsState, x: u16, y: u16) -> Option<Action> {
    if state.is_loading() {
        return None;
    }
    let rows = state.log_rows;
    if rows.contains(Position { x, y }) {
        let clicked_line = (y - rows.y) as usize;
        let target_offset = state
            .top_line()
            .saturating_add(clicked_line)
            .saturating_sub(state.visible_height / 2);
        state.scroll_offset = target_offset.min(state.max_offset());
        state.auto_scroll = false;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_service::LogEntry;
    use crate::tui::app::events::MouseState;
    use crate::tui::component::TabComponent;
    use crate::tui::tabs::Tab;
    use ratatui::{Terminal, backend::TestBackend};

    pub(crate) fn draw(state: &mut LogsState) -> String {
        let shared = SharedState {
            watcher_running: false,
            watcher_waiting: false,
            watcher_stream_down: false,
            pending_operation: None,
            current_tab: Tab::Logs,
        };
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        let mut mouse = MouseState::default();
        terminal
            .draw(|f| state.render(f, f.area(), &shared, &mut mouse))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    + "\n"
            })
            .collect()
    }

    fn entry(i: usize) -> LogEntry {
        LogEntry {
            display_time: "12-02 10:00:00".to_string(),
            full_timestamp: format!("2026-12-02 10:00:00.{i:06}+0900"),
            message: format!("line {i}"),
            level: "Default".to_string(),
        }
    }

    #[test]
    fn scrolling_up_from_the_bottom_moves_one_line() {
        let mut state = LogsState::with_history((0..50).map(entry).collect());
        draw(&mut state);
        let bottom = state.scroll_offset;
        assert!(bottom > 0 && state.auto_scroll);
        // Keys handled before the next draw (queued after a tick).
        state.go_to_bottom();
        state.scroll_up(1);
        assert_eq!(state.scroll_offset, bottom - 1);
        assert!(!state.auto_scroll);
        // A click centers the clicked line, counted from what is shown.
        state.go_to_bottom();
        let rows = state.log_rows;
        handle_mouse_click(&mut state, rows.x, rows.y);
        assert_eq!(state.scroll_offset, bottom - state.visible_height / 2);
        let out = draw(&mut state);
        assert!(out.contains("50/100K"), "{out}");
    }

    #[test]
    fn scrolling_while_loading_does_not_stop_following() {
        let (mut state, send) = LogsState::loading();
        let out = draw(&mut state);
        assert!(out.contains("Loading logs..."), "{out}");
        let shared = SharedState {
            watcher_running: false,
            watcher_waiting: false,
            watcher_stream_down: false,
            pending_operation: None,
            current_tab: Tab::Logs,
        };
        handle_key(&mut state, KeyCode::Up, &shared);
        handle_key(&mut state, KeyCode::Char('t'), &shared);
        handle_scroll(&mut state, ScrollDirection::Up);
        let rows = state.log_rows;
        handle_mouse_click(&mut state, rows.x, rows.y);
        assert!(state.auto_scroll);

        send(Ok((0..50).map(entry).collect()));
        state.process_events();
        draw(&mut state);
        assert!(state.scroll_offset > 0);
        assert_eq!(state.scroll_offset, state.max_offset());
    }

    #[test]
    fn shows_why_logs_are_missing() {
        let mut state = LogsState::with_history_result(Err("log show failed".to_string()));
        let out = draw(&mut state);
        assert!(
            out.contains("Could not read past logs: log show failed"),
            "{out}"
        );

        let mut state = LogsState::with_history(vec![entry(1)]);
        state.stream_error = Some("cannot run log".to_string());
        let out = draw(&mut state);
        assert!(out.contains("(new logs not shown)"), "{out}");
    }
}
