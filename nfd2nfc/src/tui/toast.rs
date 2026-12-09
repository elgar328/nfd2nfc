use std::time::{Duration, Instant};

use crate::tui::text_util;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap},
};

const DISPLAY_DURATION: Duration = Duration::from_secs(3);
const ERROR_DISPLAY_DURATION: Duration = Duration::from_secs(6);
const SLIDE_COLS_PER_SEC: f64 = 80.0;
const MAX_TOASTS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastLevel {
    Success,
    Error,
}

impl ToastLevel {
    fn color(&self) -> Color {
        match self {
            ToastLevel::Success => Color::Green,
            ToastLevel::Error => Color::Red,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ToastPhase {
    Display,
    SlideOut { started_at: Instant },
}

struct Toast {
    message: String,
    level: ToastLevel,
    created_at: Instant,
    phase: ToastPhase,
}

pub struct ToastState {
    toasts: Vec<Toast>,
    /// The toast width at the last render (half the content width, at least 20).
    max_width: u16,
}

/// The toast width for a content area this wide.
fn toast_width(content_width: u16) -> u16 {
    (content_width as u32 / 2).max(20) as u16
}

impl ToastState {
    pub fn new() -> Self {
        Self {
            toasts: Vec::new(),
            // As on an 80-column terminal, until the first render.
            max_width: toast_width(80),
        }
    }

    pub fn push(&mut self, message: String, level: ToastLevel) {
        if self.toasts.len() >= MAX_TOASTS
            && let Some(toast) = self
                .toasts
                .iter_mut()
                .find(|t| matches!(t.phase, ToastPhase::Display))
        {
            toast.phase = ToastPhase::SlideOut {
                started_at: Instant::now(),
            };
        }
        self.toasts.push(Toast {
            // As drawn (measured for its height and drawn).
            message: text_util::screen_text(&message),
            level,
            created_at: Instant::now(),
            phase: ToastPhase::Display,
        });
    }

    /// No toast shows (also none sliding out).
    pub fn is_empty(&self) -> bool {
        self.toasts.is_empty()
    }

    pub fn tick(&mut self) {
        if self.toasts.is_empty() {
            return;
        }
        for toast in &mut self.toasts {
            let duration = match toast.level {
                ToastLevel::Error => ERROR_DISPLAY_DURATION,
                ToastLevel::Success => DISPLAY_DURATION,
            };
            if toast.phase == ToastPhase::Display && toast.created_at.elapsed() >= duration {
                toast.phase = ToastPhase::SlideOut {
                    started_at: Instant::now(),
                };
            }
        }

        // Remove toasts that have slid off screen (as wide as when last drawn)
        let max_width = self.max_width;
        self.toasts.retain(|toast| {
            if let ToastPhase::SlideOut { started_at } = toast.phase {
                slide_offset(started_at) <= max_width + 1
            } else {
                true
            }
        });
    }

    pub fn render(&mut self, f: &mut Frame, content_area: Rect) {
        let max_width = toast_width(content_area.width);
        self.max_width = max_width;
        if self.toasts.is_empty() {
            return;
        }

        let inner_width = max_width.saturating_sub(2); // border left + right
        let mut current_y = content_area.y + 2;

        for toast in &self.toasts {
            // Lines as wrapped when drawn
            let line_count = text_util::wrapped_height(&toast.message, inner_width, true);
            let toast_height = line_count.saturating_add(2); // + top and bottom border

            // A toast taller than the room left is cut (its start shows) rather than
            // left out; none is drawn below it.
            let room = (content_area.y + content_area.height).saturating_sub(current_y);
            let cut = toast_height > room;
            if cut && room < 3 {
                break;
            }
            let toast_height = toast_height.min(room);

            let offset = match toast.phase {
                ToastPhase::Display => 0,
                ToastPhase::SlideOut { started_at } => slide_offset(started_at),
            };

            let x = content_area
                .x
                .saturating_add(content_area.width)
                .saturating_sub(max_width)
                .saturating_sub(1)
                .saturating_add(offset);

            // Skip rendering if completely off-screen
            let right_edge = content_area.x + content_area.width;
            if x >= right_edge {
                current_y += toast_height;
                continue;
            }

            // Clip width so the rect never exceeds the frame buffer boundary
            let visible_width = max_width.min(right_edge.saturating_sub(x));
            let toast_rect = Rect::new(x, current_y, visible_width, toast_height);

            let color = toast.level.color();

            // Remove right border when partially clipped for a natural slide-out effect
            let clipped = visible_width < max_width;
            let borders = if clipped {
                Borders::TOP | Borders::BOTTOM | Borders::LEFT
            } else {
                Borders::ALL
            };

            let block = Block::default()
                .borders(borders)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(color));

            let paragraph = Paragraph::new(toast.message.as_str())
                .style(Style::default().fg(color).bg(Color::Black))
                .block(block)
                .wrap(Wrap { trim: true });

            f.render_widget(Clear, toast_rect);
            f.render_widget(paragraph, toast_rect);

            if cut {
                break;
            }
            current_y += toast_height;
        }
    }
}

fn slide_offset(started_at: Instant) -> u16 {
    (started_at.elapsed().as_secs_f64() * SLIDE_COLS_PER_SEC) as u16
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn toast_fits_its_wrapped_text() {
        let mut toasts = ToastState::new();
        toasts.push(
            "Converted 12, 3 failed (2 protected items skipped): some/long/path/name — \
             Operation not permitted (os error 1)"
                .to_string(),
            ToastLevel::Error,
        );
        let mut terminal = Terminal::new(TestBackend::new(116, 30)).unwrap();
        terminal.draw(|f| toasts.render(f, f.area())).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let out: String = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    + "\n"
            })
            .collect();
        // The last line ("1)") is drawn too.
        assert!(out.contains("1)"), "{out}");
    }

    #[test]
    fn a_toast_taller_than_the_screen_is_cut() {
        let mut toasts = ToastState::new();
        toasts.push(format!("start {}", "word ".repeat(400)), ToastLevel::Error);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| toasts.render(f, f.area())).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let out: String = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    + "\n"
            })
            .collect();
        assert!(out.contains("start word"), "{out}");
    }

    #[test]
    fn slid_out_toasts_go_by_the_drawn_width() {
        let mut toasts = ToastState::new();
        toasts.push("done".to_string(), ToastLevel::Success);
        // Sliding out for a second: 80 columns to the right.
        toasts.toasts[0].phase = ToastPhase::SlideOut {
            started_at: Instant::now() - Duration::from_secs(1),
        };
        let draw = |toasts: &mut ToastState, width| {
            let mut terminal = Terminal::new(TestBackend::new(width, 10)).unwrap();
            terminal.draw(|f| toasts.render(f, f.area())).unwrap();
        };
        // 100 wide on a 200-column terminal: still on screen.
        draw(&mut toasts, 200);
        toasts.tick();
        assert_eq!(toasts.toasts.len(), 1);
        // 40 wide on an 80-column terminal: gone.
        draw(&mut toasts, 80);
        toasts.tick();
        assert!(toasts.toasts.is_empty());
    }
}
