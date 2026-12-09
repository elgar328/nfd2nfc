use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

use crate::tui::app::state::PendingWatcherOperation;

pub fn bold_fg(color: Color) -> Style {
    Style::default().fg(color).add_modifier(Modifier::BOLD)
}

pub fn key_style() -> Style {
    bold_fg(Color::Red)
}

pub fn label_style() -> Style {
    Style::default().fg(Color::Cyan)
}

pub fn dimmed_style() -> Style {
    Style::default().fg(Color::DarkGray)
}

pub fn status_running_style() -> Style {
    bold_fg(Color::Green)
}
pub fn status_stopped_style() -> Style {
    bold_fg(Color::Red)
}
pub fn status_pending_style() -> Style {
    bold_fg(Color::Yellow)
}
pub fn active_value_style() -> Style {
    bold_fg(Color::White)
}
pub fn reverse_value_style() -> Style {
    bold_fg(Color::Yellow)
}

pub fn inactive_style() -> Style {
    Style::default().fg(Color::Gray)
}

pub fn inactive_italic_style() -> Style {
    Style::default()
        .fg(Color::Gray)
        .add_modifier(Modifier::ITALIC)
}

pub fn border_style() -> Style {
    Style::default().fg(Color::Gray)
}

/// Labels for watcher status display.
pub struct StatusLabels {
    pub pending_prefix: &'static str,
    pub pending_suffix: &'static str,
    pub running: &'static str,
    /// Running, but waiting to open a watch folder.
    pub waiting: &'static str,
    /// Running, but without an event stream (retrying).
    pub stream_down: &'static str,
    /// Running, but not responding.
    pub not_responding: &'static str,
    pub stopped: &'static str,
}

/// Build a styled Span for the current watcher status.
pub fn watcher_status_span(
    pending_op: Option<PendingWatcherOperation>,
    watcher_running: bool,
    watcher_waiting: bool,
    watcher_stream_down: bool,
    watcher_not_responding: bool,
    labels: &StatusLabels,
) -> Span<'static> {
    if let Some(op) = pending_op {
        let label = format!(
            "{}{}{}",
            labels.pending_prefix,
            op.progress_str(),
            labels.pending_suffix
        );
        Span::styled(label, status_pending_style())
    } else if watcher_running && watcher_not_responding {
        Span::styled(labels.not_responding, status_pending_style())
    } else if watcher_running && watcher_waiting {
        Span::styled(labels.waiting, status_pending_style())
    } else if watcher_running && watcher_stream_down {
        Span::styled(labels.stream_down, status_pending_style())
    } else if watcher_running {
        Span::styled(labels.running, status_running_style())
    } else {
        Span::styled(labels.stopped, status_stopped_style())
    }
}
