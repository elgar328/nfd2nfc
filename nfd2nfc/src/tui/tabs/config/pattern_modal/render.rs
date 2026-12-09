use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Position},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap},
};

use nfd2nfc_core::config::Config;
use nfd2nfc_core::protect::PatternKind;

use crate::tui::app::events::MouseState;
use crate::tui::shortcuts::{ShortcutBlock, gap, shortcut_bracketed, space};
use crate::tui::tabs::config::pattern_modal::state::PatternModalState;
use crate::tui::text_util;

pub fn render_pattern_modal(
    modal: &mut PatternModalState,
    config: &Config,
    f: &mut Frame,
    mouse: &mut MouseState,
) {
    let full_area = f.area();

    // Dim the entire background including header
    f.render_widget(
        Block::default().style(Style::default().bg(Color::DarkGray)),
        full_area,
    );

    let area = super::modal_area(full_area);
    f.render_widget(Clear, area);
    f.render_widget(
        Block::default().style(Style::default().bg(Color::Black).fg(Color::White)),
        area,
    );

    let validation = modal.validation(config);
    let confirm_label = if modal.editing.is_some() {
        "Update"
    } else {
        "Add"
    };
    let mut items = vec![space()];
    if validation.is_ok() {
        items.push(shortcut_bracketed("↵", confirm_label, KeyCode::Enter));
        items.push(gap());
    }
    items.push(shortcut_bracketed("⎋", "Cancel", KeyCode::Esc));
    items.push(space());

    let title = if modal.editing.is_some() {
        " Edit protect pattern "
    } else {
        " Add protect pattern "
    };
    let inner = ShortcutBlock::new(Line::from(Span::styled(
        title,
        Style::default().fg(Color::White),
    )))
    .items(items)
    .render(f, area, mouse);

    let chunks = Layout::vertical([
        Constraint::Length(3), // Input box
        Constraint::Length(2), // Kind description
        Constraint::Length(1), // Error / hint
        Constraint::Min(1),    // Examples
    ])
    .split(inner);

    // Input box with the terminal cursor placed at the edit position (also used by IME).
    let input_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Cyan));
    let input_inner = input_block.inner(chunks[0]);
    let (text, cursor_col) = modal.input.visible(input_inner.width as usize);
    f.render_widget(Paragraph::new(text).block(input_block), chunks[0]);
    // No room for the text (a tiny terminal): no cursor.
    if input_inner.width > 0 && input_inner.height > 0 {
        f.set_cursor_position(Position::new(
            input_inner.x + cursor_col as u16,
            input_inner.y,
        ));
    }

    let gray = Style::default().fg(Color::Gray);
    let description = if modal.input.value().trim().is_empty() {
        "Enter a name (e.g. *.app) or a path starting with / or ~/."
    } else {
        match &validation {
            Ok(PatternKind::Name) => {
                "Name pattern: protects any item with a matching name, and everything inside it."
            }
            Ok(PatternKind::Path) => "Path pattern: protects this folder and everything inside it.",
            Err(_) => "",
        }
    };
    f.render_widget(
        Paragraph::new(description)
            .style(gray)
            .wrap(Wrap { trim: true }),
        chunks[1],
    );

    let status_line = match &validation {
        Err(e) if !modal.input.value().trim().is_empty() => Line::from(Span::styled(
            text_util::screen_text(e),
            Style::default().fg(Color::Red),
        )),
        // `*`, `**`, …: a valid name pattern of stars alone.
        Ok(PatternKind::Name) if modal.input.value().trim().chars().all(|c| c == '*') => {
            Line::from(Span::styled(
                "Matches every item",
                Style::default().fg(Color::Yellow),
            ))
        }
        _ => Line::default(),
    };
    f.render_widget(Paragraph::new(status_line), chunks[2]);

    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("Examples:  ", gray),
            Span::styled(
                ".*   *.app   node_modules   ~/Library",
                Style::default()
                    .fg(Color::Gray)
                    .add_modifier(Modifier::ITALIC),
            ),
        ])),
        chunks[3],
    );
}
