use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::{Alignment, Rect},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
};
use unicode_width::UnicodeWidthStr;

use crate::tui::app::events::MouseState;
use crate::tui::styles::{border_style, dimmed_style, key_style, label_style};

/// Builder for rendering a block with a bottom shortcut bar.
pub struct ShortcutBlock<'a> {
    title: Line<'a>,
    title_items: Option<Vec<(Vec<Span<'a>>, Option<KeyCode>)>>,
    items: Vec<(Vec<Span<'a>>, Option<KeyCode>)>,
}

impl<'a> ShortcutBlock<'a> {
    pub fn new(title: Line<'a>) -> Self {
        Self {
            title,
            title_items: None,
            items: Vec::new(),
        }
    }

    /// Use clickable items as the centered title instead of the plain title line.
    pub fn title_items(mut self, items: Vec<(Vec<Span<'a>>, Option<KeyCode>)>) -> Self {
        self.title_items = Some(items);
        self
    }

    pub fn items(mut self, items: Vec<(Vec<Span<'a>>, Option<KeyCode>)>) -> Self {
        self.items = items;
        self
    }

    /// Render the block with shortcuts and return the inner area for content.
    pub fn render(self, f: &mut Frame, area: Rect, mouse: &mut MouseState) -> Rect {
        let bottom_y = area.bottom().saturating_sub(1);
        let base_x = area.x + 1;

        // The bottom title is drawn inside the borders on the last row (nothing of
        // it when the area has no rows: `bottom_y` then is the row above).
        let bar = Rect::new(base_x, bottom_y, area.width.saturating_sub(2), 1).intersection(area);
        let shortcut_spans = mouse.add_shortcuts_within(self.items, base_x, bottom_y, bar);
        let shortcuts = Line::from(shortcut_spans);

        let mut block = Block::default()
            .borders(Borders::ALL)
            .border_style(border_style())
            .title_bottom(shortcuts.left_aligned());
        if self.title_items.is_none() {
            block = block.title(self.title).title_alignment(Alignment::Center);
        }

        let inner = block.inner(area);
        f.render_widget(block, area);

        // Draw clickable title items centered on the top border (not where it is
        // also the bottom one, which holds the shortcuts).
        if let Some(items) = self.title_items.filter(|_| area.height >= 2) {
            let width: u16 = items
                .iter()
                .flat_map(|(spans, _)| spans.iter())
                .map(|s| s.content.width() as u16)
                .sum();
            let available = area.width.saturating_sub(2);
            let x = area.x + 1 + available.saturating_sub(width) / 2;
            let drawn = Rect::new(x, area.y, width.min(available), 1).intersection(area);
            let spans = mouse.add_shortcuts_within(items, x, area.y, drawn);
            f.render_widget(Paragraph::new(Line::from(spans)), drawn);
        }
        inner
    }
}

// ─────────────────────────────────────────────────────────────
// Shortcut item helpers
// ─────────────────────────────────────────────────────────────

/// Active shortcut: key highlighted in red, label in cyan.
pub fn shortcut<'a>(
    key: &'a str,
    label: &'a str,
    code: KeyCode,
) -> (Vec<Span<'a>>, Option<KeyCode>) {
    (
        vec![
            Span::styled(key, key_style()),
            Span::styled(label, label_style()),
        ],
        Some(code),
    )
}

/// Dimmed shortcut: both key and label rendered in dimmed style, no click area.
pub fn shortcut_dimmed<'a>(key: &'a str, label: &'a str) -> (Vec<Span<'a>>, Option<KeyCode>) {
    (
        vec![
            Span::styled(key, dimmed_style()),
            Span::styled(label, dimmed_style()),
        ],
        None,
    )
}

/// Bracketed shortcut: `[key]label` with key highlighted, label in cyan.
pub fn shortcut_bracketed<'b>(
    key: &'b str,
    label: &'b str,
    code: KeyCode,
) -> (Vec<Span<'b>>, Option<KeyCode>) {
    (
        vec![
            Span::styled("[", label_style()),
            Span::styled(key, key_style()),
            Span::styled("]", label_style()),
            Span::styled(label, label_style()),
        ],
        Some(code),
    )
}

/// Navigation arrow keys: `[←↑↓→]Navigate`
pub fn nav_arrows() -> Vec<(Vec<Span<'static>>, Option<KeyCode>)> {
    vec![
        (vec![Span::styled("[", label_style())], None),
        (vec![Span::styled("←", key_style())], Some(KeyCode::Left)),
        (vec![Span::styled("↑", key_style())], Some(KeyCode::Up)),
        (vec![Span::styled("↓", key_style())], Some(KeyCode::Down)),
        (vec![Span::styled("→", key_style())], Some(KeyCode::Right)),
        (
            vec![
                Span::styled("]", label_style()),
                Span::styled("Navigate", label_style()),
            ],
            None,
        ),
    ]
}

/// Render option items centered horizontally within the given area.
pub fn render_centered_options(
    items: Vec<(Vec<Span>, Option<KeyCode>)>,
    area: Rect,
    f: &mut Frame,
    mouse: &mut MouseState,
) {
    let total_width: u16 = items
        .iter()
        .flat_map(|(spans, _)| spans.iter())
        .map(|s| s.content.width() as u16)
        .sum();
    let x_start = area.x + (area.width.saturating_sub(total_width)) / 2;
    // On the first row of the area; nothing in an area without rows.
    let drawn = Rect::new(
        x_start,
        area.y,
        total_width.min(area.width),
        area.height.min(1),
    );
    let spans = mouse.add_shortcuts_within(items, x_start, area.y, drawn);
    f.render_widget(Paragraph::new(Line::from(spans)), drawn);
}

/// Single space separator.
pub fn space() -> (Vec<Span<'static>>, Option<KeyCode>) {
    (vec![Span::raw(" ")], None)
}

/// Double space gap.
pub fn gap() -> (Vec<Span<'static>>, Option<KeyCode>) {
    (vec![Span::raw("  ")], None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn block_shortcut_areas_stay_inside_the_block() {
        let a = Some(KeyCode::Char('a'));
        let long = || vec![(vec![Span::raw("x".repeat(20))], Some(KeyCode::Char('a')))];
        let draw = |title: bool| {
            let mut terminal = Terminal::new(TestBackend::new(30, 5)).unwrap();
            let mut mouse = MouseState::default();
            terminal
                .draw(|f| {
                    let block = ShortcutBlock::new(Line::from("t"));
                    let block = if title {
                        block.title_items(long())
                    } else {
                        block.items(long())
                    };
                    block.render(f, Rect::new(2, 0, 10, 5), &mut mouse);
                })
                .unwrap();
            mouse
        };
        // Drawn from column 3 to 10, inside the borders of a block at 2..12.
        let bar = draw(false);
        assert_eq!((bar.key_at(3, 4), bar.key_at(10, 4)), (a, a));
        assert_eq!((bar.key_at(11, 4), bar.key_at(20, 4)), (None, None));
        let title = draw(true);
        assert_eq!((title.key_at(3, 0), title.key_at(10, 0)), (a, a));
        assert_eq!((title.key_at(11, 0), title.key_at(20, 0)), (None, None));
    }

    #[test]
    fn centered_option_areas_stay_in_their_area() {
        let mut terminal = Terminal::new(TestBackend::new(20, 1)).unwrap();
        let mut mouse = MouseState::default();
        terminal
            .draw(|f| {
                let items = vec![
                    (vec![Span::raw("ab")], None),
                    (vec![Span::raw("cdefgh")], Some(KeyCode::Char('m'))),
                ];
                render_centered_options(items, Rect::new(5, 0, 4, 1), f, &mut mouse);
            })
            .unwrap();
        // "cdefgh" starts at 7; only 7 and 8 are within the area.
        let keys: Vec<_> = (0..20).map(|x| mouse.key_at(x, 0)).collect();
        let m = Some(KeyCode::Char('m'));
        assert_eq!(keys.iter().filter(|k| **k == m).count(), 2);
        assert_eq!((keys[7], keys[8], keys[9]), (m, m, None));
    }

    #[test]
    fn centered_options_stay_in_their_area() {
        let mut terminal = Terminal::new(TestBackend::new(20, 1)).unwrap();
        let mut mouse = MouseState::default();
        terminal
            .draw(|f| {
                let items = vec![(vec![Span::raw("0123456789")], None)];
                render_centered_options(items, Rect::new(5, 0, 4, 1), f, &mut mouse);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let row: String = (0..20).map(|x| buffer[(x, 0)].symbol()).collect();
        assert_eq!(row, format!("{}0123{}", " ".repeat(5), " ".repeat(11)));
    }
}
