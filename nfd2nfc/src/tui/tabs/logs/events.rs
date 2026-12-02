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
        // A click that leaves the end shown keeps following it.
        state.auto_scroll = state.scroll_offset >= state.max_offset();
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

    fn shared() -> SharedState {
        SharedState {
            watcher_running: false,
            watcher_waiting: false,
            watcher_stream_down: false,
            pending_operation: None,
            current_tab: Tab::Logs,
        }
    }

    /// Ticks on another tab read nothing (no `log` process is started).
    #[test]
    fn nothing_is_read_before_the_tab_is_shown() {
        let mut state = LogsState::new();
        let home = SharedState {
            current_tab: Tab::Home,
            ..shared()
        };
        assert!(state.tick(&home).is_none());
        assert!(!state.is_started());
        assert!(state.is_loading());
        let out = draw(&mut state);
        assert!(out.contains("Loading logs..."), "{out}");
    }

    /// The text of a toast `action`, if it is one.
    fn toast(action: Option<Action>) -> Option<String> {
        match action {
            Some(Action::ShowToast { message, is_error }) => {
                assert!(is_error);
                Some(message)
            }
            _ => None,
        }
    }

    fn messages(state: &LogsState) -> Vec<&str> {
        state.entries.iter().map(|e| e.message.as_str()).collect()
    }

    #[test]
    fn shows_when_the_stream_ends() {
        let (mut state, live) = LogsState::with_live(vec![entry(1)]);
        live.send(entry(2)).unwrap();
        state.process_events();
        assert_eq!(state.entries.len(), 2);
        assert!(state.stream_error.is_none());

        assert_eq!(toast(state.tick(&shared())), None);

        drop(live);
        // A toast says why, once; the title keeps saying it.
        assert_eq!(
            toast(state.tick(&shared())).as_deref(),
            Some("New logs stopped: log stream ended")
        );
        assert_eq!(state.stream_error.as_deref(), Some("log stream ended"));
        assert_eq!(toast(state.tick(&shared())), None);
        let out = draw(&mut state);
        assert!(out.contains("(new logs not shown)"), "{out}");
    }

    /// A `log` process that exits: its status is the reason.
    #[test]
    fn a_stream_that_exits_says_how() {
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "exit 3"]);
        let (stream, entries) =
            crate::log_service::LogStream::spawn(command, std::process::Stdio::null()).unwrap();
        let mut state = LogsState::with_history(vec![]);
        state.follow(stream, entries);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut notice = None;
        while state.stream_error.is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "the stream did not end"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
            notice = toast(state.tick(&shared()));
        }
        assert_eq!(
            state.stream_error.as_deref(),
            Some("log stream ended (exit status 3)")
        );
        assert_eq!(
            notice.as_deref(),
            Some("New logs stopped: log stream ended (exit status 3)")
        );
    }

    #[test]
    fn a_history_thread_without_a_result_ends_loading() {
        let (mut state, send) = LogsState::loading();
        drop(send);
        state.process_events();
        assert!(!state.is_loading());
        let out = draw(&mut state);
        assert!(out.contains("Could not read past logs"), "{out}");
    }

    #[test]
    fn live_entries_before_the_history_are_merged_once() {
        let (mut state, history, live) = LogsState::loading_with_live();
        live.send(entry(1)).unwrap();
        live.send(entry(2)).unwrap();
        history.send(Ok(vec![entry(0), entry(1)])).unwrap();
        state.process_events();
        assert!(!state.is_loading());
        assert_eq!(messages(&state), ["line 0", "line 1", "line 2"]);
    }

    #[test]
    fn a_live_entry_already_in_the_history_is_dropped_after_the_merge() {
        let (mut state, history, live) = LogsState::loading_with_live();
        history.send(Ok(vec![entry(0), entry(1)])).unwrap();
        state.process_events();
        // Sent before the past logs were read, but received after the merge.
        live.send(entry(1)).unwrap();
        live.send(entry(2)).unwrap();
        state.process_events();
        assert_eq!(messages(&state), ["line 0", "line 1", "line 2"]);
    }

    /// Once the stream is past the past logs, an older timestamp (a clock set back)
    /// is a new entry.
    #[test]
    fn entries_after_a_newer_one_are_all_shown() {
        let (mut state, history, live) = LogsState::loading_with_live();
        history.send(Ok(vec![entry(5)])).unwrap();
        state.process_events();
        live.send(entry(6)).unwrap();
        live.send(entry(1)).unwrap();
        state.process_events();
        assert_eq!(messages(&state), ["line 5", "line 6", "line 1"]);
    }

    /// Without a newer entry, the cutoff ends with its window: an older timestamp
    /// that comes later is a new entry.
    #[test]
    fn the_cutoff_ends_after_its_window() {
        let (mut state, history, live) = LogsState::loading_with_live();
        history.send(Ok(vec![entry(5)])).unwrap();
        state.process_events();
        live.send(entry(4)).unwrap();
        state.process_events();
        assert_eq!(messages(&state), ["line 5"]);

        state.age_history_cutoff(std::time::Duration::from_secs(6));
        live.send(entry(3)).unwrap();
        state.process_events();
        assert_eq!(messages(&state), ["line 5", "line 3"]);
    }

    #[test]
    fn scrolling_at_the_end_keeps_following() {
        // All lines fit, or there are none: up, a click and Top leave the end shown.
        for entries in [(0..3).map(entry).collect(), vec![]] {
            let mut state = LogsState::with_history(entries);
            draw(&mut state);
            handle_key(&mut state, KeyCode::Up, &shared());
            assert!(state.auto_scroll);
            let rows = state.log_rows;
            handle_mouse_click(&mut state, rows.x, rows.y);
            assert!(state.auto_scroll);
            handle_key(&mut state, KeyCode::Char('t'), &shared());
            assert!(state.auto_scroll);
        }

        // A click on the last line keeps the end shown.
        let mut state = LogsState::with_history((0..50).map(entry).collect());
        draw(&mut state);
        let rows = state.log_rows;
        handle_mouse_click(&mut state, rows.x, rows.bottom() - 1);
        assert!(state.auto_scroll);

        // Still following, so new lines scroll into view.
        let (mut state, live) = LogsState::with_live(vec![entry(0)]);
        draw(&mut state);
        let rows = state.log_rows;
        handle_mouse_click(&mut state, rows.x, rows.bottom() - 1);
        for i in 1..50 {
            live.send(entry(i)).unwrap();
        }
        state.process_events();
        draw(&mut state);
        assert!(state.max_offset() > 0);
        assert_eq!(state.top_line(), state.max_offset());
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
        // No stream here: nothing says it ended.
        assert!(state.stream_error.is_none());
        let out = draw(&mut state);
        assert!(!out.contains("(new logs not shown)"), "{out}");
        state.stream_error = Some("cannot run log".to_string());
        let out = draw(&mut state);
        assert!(out.contains("(new logs not shown)"), "{out}");
    }
}
