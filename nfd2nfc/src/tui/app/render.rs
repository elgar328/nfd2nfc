use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
};
use strum::IntoEnumIterator;

use crate::tui::app::events::MouseState;
use crate::tui::app::state::App;
use crate::tui::component::{SharedState, TabComponent};
use crate::tui::styles::{StatusLabels, bold_fg, border_style, key_style, watcher_status_span};
use crate::tui::tabs::Tab;
use crate::tui::text_util;

pub struct AppLayout {
    pub header: Rect,
    pub content: Rect,
}

pub fn layout(area: Rect) -> AppLayout {
    let chunks = Layout::vertical([Constraint::Length(3), Constraint::Min(0)]).split(area);
    AppLayout {
        header: chunks[0],
        content: chunks[1],
    }
}

pub fn draw(f: &mut Frame, app: &mut App) {
    // Set default style for entire screen (black background, white foreground)
    let area = f.area();
    f.buffer_mut()
        .set_style(area, Style::default().bg(Color::Black).fg(Color::White));

    // Clear all click areas before rendering (each component will populate them)
    app.mouse_state.clear();

    let app_layout = layout(area);
    draw_header(f, app, app_layout.header);
    draw_content(f, app, app_layout.content);
    app.toast.render(f, app_layout.content);

    // Last: what the terminal gets is composed (NFD Hangul draws badly).
    text_util::compose_cells(f.buffer_mut());
}

fn draw_header(f: &mut Frame, app: &mut App, area: Rect) {
    let shared = app.shared_state();
    render_header(f, area, &shared, &mut app.mouse_state);
}

/// The header: the tab titles (clickable) and the watcher status.
pub fn render_header(f: &mut Frame, area: Rect, shared: &SharedState, mouse: &mut MouseState) {
    let current = shared.current_tab;
    let divider = " │ ";

    // Status indicator (shows pending operation if in progress)
    let status = Line::from(watcher_status_span(
        shared.pending_operation,
        shared.watcher_running,
        shared.watcher_waiting,
        shared.watcher_stream_down,
        shared.watcher_not_responding,
        &StatusLabels {
            pending_prefix: " ◐ ",
            pending_suffix: " ",
            running: " ● Running ",
            waiting: " ◐ Waiting ",
            stream_down: " ◐ Not watching (retrying) ",
            not_responding: " ◐ Not responding ",
            stopped: " ○ Stopped ",
        },
    ));

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style())
        .title(Span::styled(" NFD2NFC ", Style::default().fg(Color::White)))
        .title(status.right_aligned());

    let inner = block.inner(area);
    f.render_widget(block, area);

    // Build tab items — add_shortcuts_within registers click areas and returns spans
    let mut items: Vec<(Vec<Span>, Option<crossterm::event::KeyCode>)> = Vec::new();
    // Leading space to match original Tabs widget padding
    items.push((vec![Span::raw(" ")], None));
    items.extend(Tab::iter().enumerate().flat_map(|(i, tab)| {
        let superscript_style = key_style();
        let title_style = if tab == current {
            bold_fg(Color::LightCyan)
        } else {
            Style::default().fg(Color::White)
        };
        let mut result = Vec::new();
        if i > 0 {
            result.push((
                vec![Span::styled(divider, Style::default().fg(Color::Gray))],
                None,
            ));
        }
        result.push((
            vec![
                Span::styled(tab.superscript(), superscript_style),
                Span::styled(tab.title(), title_style),
            ],
            Some(tab.key()),
        ));
        result
    }));

    // One row inside the borders: nothing (drawn or clickable) without one.
    let tabs_row = Rect {
        height: inner.height.min(1),
        ..inner
    };
    let spans = mouse.add_shortcuts_within(items, inner.x, inner.y, tabs_row);

    // Render tabs directly using the same spans used for click areas
    f.render_widget(Paragraph::new(Line::from(spans)), tabs_row);
}

fn draw_content(f: &mut Frame, app: &mut App, area: Rect) {
    let shared = app.shared_state();
    match app.current_tab {
        Tab::Home => app.home.render(f, area, &shared, &mut app.mouse_state),
        Tab::Config => app.config.render(f, area, &shared, &mut app.mouse_state),
        Tab::Logs => app.logs.render(f, area, &shared, &mut app.mouse_state),
        Tab::Browser => app.browser.render(f, area, &shared, &mut app.mouse_state),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyCode;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn header_tab_areas_stay_inside_the_header() {
        let mut terminal = Terminal::new(TestBackend::new(20, 3)).unwrap();
        let mut mouse = MouseState::default();
        let shared = SharedState {
            watcher_running: true,
            watcher_waiting: false,
            watcher_stream_down: false,
            watcher_not_responding: false,
            pending_operation: None,
            current_tab: Tab::Home,
        };
        terminal
            .draw(|f| render_header(f, f.area(), &shared, &mut mouse))
            .unwrap();
        assert_eq!(mouse.key_at(2, 1), Some(KeyCode::Char('1')));
        // The right border and beyond: nothing (the tabs that do not fit are cut).
        for x in 19..40 {
            assert_eq!(mouse.key_at(x, 1), None, "x = {x}");
        }
        for (x, y) in (0..40).flat_map(|x| (0..3).map(move |y| (x, y))) {
            assert_ne!(mouse.key_at(x, y), Some(KeyCode::Char('4')));
        }
        mouse.assert_areas_match(terminal.backend().buffer());
    }

    #[test]
    fn header_without_an_inner_row_draws_no_tabs() {
        let mut terminal = Terminal::new(TestBackend::new(40, 2)).unwrap();
        let mut mouse = MouseState::default();
        let shared = SharedState {
            watcher_running: true,
            watcher_waiting: false,
            watcher_stream_down: false,
            watcher_not_responding: false,
            pending_operation: None,
            current_tab: Tab::Home,
        };
        terminal
            .draw(|f| render_header(f, f.area(), &shared, &mut mouse))
            .unwrap();
        // Not drawn over the bottom border, and nothing to click.
        let buffer = terminal.backend().buffer();
        let bottom: String = (0..40).map(|x| buffer[(x, 1)].symbol()).collect();
        assert!(!bottom.contains("Home"), "{bottom}");
        for (x, y) in (0..40).flat_map(|x| (0..2).map(move |y| (x, y))) {
            assert_eq!(mouse.key_at(x, y), None, "({x}, {y})");
        }
    }

    #[test]
    fn header_shows_a_watcher_that_does_not_respond() {
        let mut terminal = Terminal::new(TestBackend::new(80, 3)).unwrap();
        let mut mouse = MouseState::default();
        let shared = SharedState {
            watcher_running: true,
            // Not responding wins over the state line it last wrote.
            watcher_waiting: true,
            watcher_stream_down: false,
            watcher_not_responding: true,
            pending_operation: None,
            current_tab: Tab::Home,
        };
        terminal
            .draw(|f| render_header(f, f.area(), &shared, &mut mouse))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let top: String = (0..80).map(|x| buffer[(x, 0)].symbol()).collect();
        assert!(top.contains("◐ Not responding"), "{top}");
        assert!(!top.contains("Waiting"), "{top}");
    }
}
