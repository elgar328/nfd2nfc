use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Paragraph},
};

use crate::tui::app::events::MouseState;
use crate::tui::component::SharedState;
use crate::tui::shortcuts::{ShortcutBlock, gap, shortcut, shortcut_dimmed, space};
use crate::tui::styles::{StatusLabels, dimmed_style, status_pending_style, watcher_status_span};
use crate::tui::tabs::home::state::HomeState;
use crate::tui::text_util::truncate_start;
use crate::version::Update;

const HOME_CONTENT_WIDTH: u16 = 46;

pub const ASCII_LOGO: &str = r#"o   o o--o o-o    --  o   o o--o   o-o
|\  | |    |  \  o  o |\  | |     /   
| \ | O-o  |   O   /  | \ | O-o  O    
|  \| |    |  /   /   |  \| |     \   
o   o o    o-o   o--o o   o o      o-o
"#;

pub fn render(
    state: &mut HomeState,
    f: &mut Frame,
    area: Rect,
    shared: &SharedState,
    mouse: &mut MouseState,
) {
    // Build shortcuts for title_bottom (dimmed during pending operations)
    let items = if shared.pending_operation.is_some() {
        vec![
            space(),
            shortcut_dimmed("S", "tart/Stop"),
            gap(),
            shortcut_dimmed("R", "estart"),
            gap(),
            shortcut("Q", "uit", KeyCode::Char('q')),
            space(),
        ]
    } else if shared.watcher_running {
        vec![
            space(),
            shortcut("S", "top", KeyCode::Char('s')),
            gap(),
            shortcut("R", "estart", KeyCode::Char('r')),
            gap(),
            shortcut("Q", "uit", KeyCode::Char('q')),
            space(),
        ]
    } else {
        vec![
            space(),
            shortcut("S", "tart", KeyCode::Char('s')),
            gap(),
            shortcut("Q", "uit", KeyCode::Char('q')),
            space(),
        ]
    };

    let inner = ShortcutBlock::new(Line::from(" Home "))
        .items(items)
        .render(f, area, mouse);

    let update = state.update.as_ref().filter(|u| !u.is_up_to_date());
    let has_update = update.is_some();
    // While the watcher waits to open a folder, two lines under the status say which
    // (not while a watcher operation runs: the state is not read again meanwhile).
    let waiting = state
        .waiting
        .as_deref()
        .filter(|_| shared.watcher_running && shared.pending_operation.is_none());
    let status_height: u16 = if waiting.is_some() { 3 } else { 1 };
    let content_height: u16 = 14 + status_height + u16::from(has_update);

    let centered = center_rect(inner, HOME_CONTENT_WIDTH, content_height);

    let mut constraints = vec![
        Constraint::Length(6),             // Logo
        Constraint::Length(status_height), // Status (+ what it waits for)
        Constraint::Length(1),             // Separator line
        Constraint::Length(3),             // Description (2 lines + margin)
        Constraint::Length(3),             // Example box
        Constraint::Length(1),             // Repository URL + version
    ];
    if has_update {
        constraints.push(Constraint::Length(1)); // Update notification
    }

    let chunks = Layout::vertical(constraints).split(centered);

    // Logo
    let logo = Paragraph::new(ASCII_LOGO)
        .style(Style::default().fg(Color::Cyan))
        .alignment(Alignment::Center);
    f.render_widget(logo, chunks[0]);

    // Watcher status (shows pending operation if in progress)
    let status_text = watcher_status_span(
        shared.pending_operation,
        shared.watcher_running,
        shared.watcher_waiting,
        shared.watcher_stream_down,
        shared.watcher_not_responding,
        &StatusLabels {
            pending_prefix: "  ",
            pending_suffix: "  ",
            running: "  Running  ",
            waiting: "  Waiting  ",
            stream_down: "  Not watching (retrying)  ",
            not_responding: "  Not responding  ",
            stopped: "  Stopped  ",
        },
    );

    let mut status_lines = vec![Line::from(vec![Span::raw("Watcher Status: "), status_text])];
    if let Some(folder) = waiting {
        let prefix = "Waiting to open ";
        let room = (HOME_CONTENT_WIDTH as usize).saturating_sub(prefix.len());
        status_lines.push(Line::from(vec![
            Span::raw(prefix),
            Span::styled(truncate_start(folder, room), status_pending_style()),
        ]));
        status_lines.push(Line::styled(
            "macOS may be asking for permission",
            dimmed_style(),
        ));
    }

    let status = Paragraph::new(status_lines).alignment(Alignment::Center);
    f.render_widget(status, chunks[1]);

    // Separator line
    let separator = Paragraph::new("─".repeat(HOME_CONTENT_WIDTH as usize)).style(dimmed_style());
    f.render_widget(separator, chunks[2]);

    // Description text
    let description = Paragraph::new(
        "Automatically converts NFD filenames to NFC\n\
         for seamless cross-platform compatibility.",
    )
    .alignment(Alignment::Center)
    .style(Style::default().fg(Color::White));
    f.render_widget(description, chunks[3]);

    // Example box
    let example_content = "ㅇㅅㄱㄹ.txt -> 일상기록.txt";
    let example = Paragraph::new(example_content)
        .alignment(Alignment::Center)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(dimmed_style()),
        );
    f.render_widget(example, chunks[4]);

    // Repository URL (left) and version (right)
    let url = Paragraph::new("github.com/elgar328/nfd2nfc")
        .style(dimmed_style())
        .alignment(Alignment::Left);
    f.render_widget(url, chunks[5]);

    let version = Paragraph::new(format!("v{}", env!("CARGO_PKG_VERSION")))
        .style(dimmed_style())
        .alignment(Alignment::Right);
    f.render_widget(version, chunks[5]);

    // Update notification
    let update_text = match update {
        Some(Update::Available(ver)) => {
            Some(format!("v{ver} available. Run: brew upgrade nfd2nfc"))
        }
        Some(Update::ComingToHomebrew(ver)) => {
            Some(format!("v{ver} coming to brew upgrade within a day"))
        }
        Some(Update::UpToDate(_)) | None => None,
    };
    if let Some(update_text) = update_text {
        let cyan = Style::default().fg(Color::Cyan);
        let update = Paragraph::new(Span::styled(update_text, cyan)).alignment(Alignment::Left);
        f.render_widget(update, chunks[6]);
    }
}

fn center_rect(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    let y = area.y + (area.height.saturating_sub(height)) / 2;
    Rect::new(x, y, width, height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::state::PendingWatcherOperation;
    use crate::tui::tabs::Tab;
    use ratatui::{Terminal, backend::TestBackend};

    fn draw(state: &mut HomeState, running: bool) -> String {
        draw_pending(state, running, None)
    }

    fn draw_pending(
        state: &mut HomeState,
        running: bool,
        pending_operation: Option<PendingWatcherOperation>,
    ) -> String {
        let shared = SharedState {
            watcher_running: running,
            watcher_waiting: state.waiting.is_some(),
            watcher_stream_down: state.stream_down,
            watcher_not_responding: state.not_responding,
            pending_operation,
            current_tab: Tab::Home,
        };
        let mut terminal = Terminal::new(TestBackend::new(80, 30)).unwrap();
        let mut mouse = MouseState::default();
        terminal
            .draw(|f| render(state, f, f.area(), &shared, &mut mouse))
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
    fn shows_the_folder_the_watcher_waits_for() {
        let mut state = HomeState::offline();
        let plain = draw(&mut state, true);
        assert!(plain.contains("Running"), "{plain}");
        assert!(!plain.contains("Waiting"));

        state.waiting = Some("~/Library/CloudStorage/Some Drive/아주 긴 폴더 이름".into());
        let out = draw(&mut state, true);
        assert!(out.contains("Waiting to open"), "{out}");
        // Cut at the front to fit (wide characters show with a padding cell here).
        assert!(out.contains("Waiting to open …/Some Drive/"), "{out}");
        assert!(out.contains("macOS may be asking for permission"), "{out}");
        // The rest of the page is still there.
        assert!(out.contains("github.com/elgar328/nfd2nfc"), "{out}");
    }

    #[test]
    fn hides_the_wait_during_a_watcher_operation() {
        let mut state = HomeState::offline();
        state.waiting = Some("~/Desktop".into());
        let out = draw_pending(&mut state, true, Some(PendingWatcherOperation::Stopping));
        assert!(out.contains("Stopping..."), "{out}");
        assert!(!out.contains("Waiting to open"), "{out}");
    }

    #[test]
    fn shows_a_watcher_without_event_stream() {
        let mut state = HomeState::offline();
        state.stream_down = true;
        let out = draw(&mut state, true);
        assert!(out.contains("Not watching (retrying)"), "{out}");
        // Only while it runs.
        let out = draw(&mut state, false);
        assert!(out.contains("Stopped"), "{out}");
        assert!(!out.contains("Not watching"), "{out}");
    }

    #[test]
    fn shows_a_watcher_that_does_not_respond() {
        let mut state = HomeState::offline();
        state.not_responding = true;
        let out = draw(&mut state, true);
        assert!(out.contains("Not responding"), "{out}");
        // It can still be stopped and restarted.
        assert!(out.contains("top") && out.contains("estart"), "{out}");
    }

    #[test]
    fn shows_how_to_get_a_newer_release() {
        let mut state = HomeState::offline();
        let out = draw(&mut state, true);
        assert!(!out.contains("v9.0.0"), "{out}");

        state.update = Some(Update::Available("9.0.0".into()));
        let out = draw(&mut state, true);
        assert!(
            out.contains("v9.0.0 available. Run: brew upgrade nfd2nfc"),
            "{out}"
        );

        state.update = Some(Update::ComingToHomebrew("9.0.0".into()));
        let out = draw(&mut state, true);
        assert!(
            out.contains("v9.0.0 coming to brew upgrade within a day"),
            "{out}"
        );
        assert!(!out.contains("Run: brew upgrade"), "{out}");
    }
}
