use crate::tui::text_util;
use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, Paragraph},
};

use crate::tui::app::events::MouseState;
use crate::tui::component::SharedState;
use crate::tui::dir_browser::{SelectionKind, UnicodeForm};
use crate::tui::shortcuts::{
    ShortcutBlock, gap, nav_arrows, render_centered_options, shortcut, shortcut_bracketed, space,
};
use crate::tui::styles::{
    active_value_style, bold_fg, dimmed_style, inactive_italic_style, inactive_style, key_style,
    label_style, reverse_value_style,
};
use crate::tui::tabs::browser::state::{BrowserAction, BrowserState};
use nfd2nfc_core::utils::abbreviate_home_path;
use unicode_width::UnicodeWidthStr;

pub fn render(
    state: &mut BrowserState,
    f: &mut Frame,
    area: Rect,
    _shared: &SharedState,
    mouse: &mut MouseState,
) {
    // No Convert where Enter does nothing (see `current_action`).
    let kind = state.dir_browser.selection_kind();
    let hide_convert = state.current_action().is_none();

    // While a conversion runs, Convert and the options cannot be used.
    let busy = state.converting.is_some();

    let mut items: Vec<(Vec<Span>, Option<KeyCode>)> = vec![space()];
    if busy {
        items.push((vec![Span::styled("[↵]Convert", dimmed_style())], None));
        items.push(gap());
    } else if !hide_convert {
        items.push(shortcut_bracketed("↵", "Convert", KeyCode::Enter));
        items.push(gap());
    }
    items.extend(nav_arrows());
    items.extend(vec![
        gap(),
        shortcut_bracketed(".", "Hidden", KeyCode::Char('.')),
        gap(),
        shortcut("Q", "uit", KeyCode::Char('q')),
        space(),
    ]);

    let inner = ShortcutBlock::new(Line::from(" Browser "))
        .items(items)
        .render(f, area, mouse);

    // Current path text
    let path_text = text_util::screen_text(&abbreviate_home_path(
        state
            .dir_browser
            .selected_entry()
            .filter(|e| !e.is_parent)
            .map(|e| e.path.as_path())
            .unwrap_or(&state.dir_browser.current_dir),
    ));

    // Calculate dynamic path height based on text width and available inner width
    // inner.width - 2 accounts for the Path block's left/right borders
    let path_lines =
        text_util::wrapped_height(&path_text, inner.width.saturating_sub(2), false).clamp(1, 3);
    let path_height = path_lines + 2; // +2 for top/bottom borders

    let chunks = Layout::vertical([
        Constraint::Length(path_height), // Current path (dynamic)
        Constraint::Min(5),              // File list
        Constraint::Length(2),           // Options
    ])
    .split(inner);

    // Current path
    let path_block = Block::default()
        .borders(Borders::ALL)
        .border_type(ratatui::widgets::BorderType::Rounded)
        .title(" Path ");
    let path_para = Paragraph::new(path_text)
        .block(path_block)
        .style(Style::default().fg(Color::Cyan))
        .wrap(ratatui::widgets::Wrap { trim: false });

    f.render_widget(path_para, chunks[0]);

    // File list
    let selected_idx = state.dir_browser.list_state.selected();

    let items: Vec<ListItem> = state
        .dir_browser
        .entries
        .iter()
        .enumerate()
        .map(|(i, entry)| {
            if entry.is_parent {
                ListItem::new(Line::from(vec![
                    Span::styled("📂", Style::default().fg(Color::Yellow)),
                    Span::styled("..", Style::default().fg(Color::Yellow)),
                ]))
            } else {
                let icon = if entry.is_dir { "📁" } else { "📄" };
                let style = if entry.is_dir {
                    Style::default().fg(Color::Cyan)
                } else {
                    Style::default()
                };

                let mut spans = vec![
                    Span::styled(icon, style),
                    Span::styled(text_util::screen_text(&entry.name), style),
                ];

                if entry.form != UnicodeForm::Invariant {
                    let is_selected = selected_idx == Some(i);
                    let badge_style = if is_selected {
                        Style::default().fg(entry.form.color()).bg(Color::DarkGray)
                    } else {
                        Style::default().fg(Color::Black).bg(entry.form.color())
                    };
                    spans.push(Span::raw(" "));
                    spans.push(Span::styled(
                        format!("[{}]", entry.form.as_str()),
                        badge_style,
                    ));
                }

                ListItem::new(Line::from(spans))
            }
        })
        .collect();

    let list_block = Block::default()
        .borders(Borders::ALL)
        .border_type(ratatui::widgets::BorderType::Rounded)
        .title(" Files ");
    state.dir_browser.list_rows = list_block.inner(chunks[1]);
    let list = List::new(items)
        .block(list_block)
        .highlight_style(Style::default().bg(Color::DarkGray));

    f.render_stateful_widget(list, chunks[1], &mut state.dir_browser.list_state);
    state.dir_browser.render_read_error(f);

    // Bottom menu logic based on SelectionKind
    let selected_form = state.dir_browser.selected_entry().map(|e| e.form);

    let gray = inactive_style();
    let gray_italic = inactive_italic_style();
    let active_key = key_style();
    let active_label = label_style();
    let active_text = active_value_style();
    let reverse_text = reverse_value_style();

    let current = state.current_action();
    let name_label = |action| match (action, selected_form) {
        (BrowserAction::Convert, Some(UnicodeForm::Mixed)) => "Convert (Mixed→NFC)",
        (BrowserAction::Convert, _) => "Convert (NFD→NFC)",
        (BrowserAction::Reverse, _) => "Reverse (NFC→NFD)",
    };
    let (action_key_style, action_label_style, action_text, action_text_style) = match current {
        None => (gray, gray, "N/A", gray_italic),
        // Follows the name (gray)
        Some((action, false)) => (gray, gray, name_label(action), gray_italic),
        // A folder conversion: chosen with `t` (active)
        Some((BrowserAction::Convert, true)) => {
            (active_key, active_label, "Convert (NFD→NFC)", active_text)
        }
        Some((BrowserAction::Reverse, true)) => {
            (active_key, active_label, "Reverse (NFC→NFD)", reverse_text)
        }
    };

    let (mode_key_style, mode_label_style, mode_text, mode_text_style) = match kind {
        _ if kind.is_inactive() => (gray, gray, "N/A", gray_italic),
        SelectionKind::FileUnicode => (gray, gray, "Name only", gray_italic),
        _ => (
            active_key,
            active_label,
            state.mode.as_str(),
            active_value_style(),
        ),
    };

    // Click areas, none while a conversion runs: Action where `t` changes it (a
    // folder conversion); Mode for folders; Protect where a conversion would use it.
    let action_clickable = !busy && matches!(current, Some((_, true)));
    let mode_clickable = !busy && kind.is_dir();

    // Register click areas for Action and Mode options (centered)
    let options_area = chunks[2];
    let action_spans = vec![
        Span::styled("Ac", action_label_style),
        Span::styled("t", action_key_style),
        Span::styled("ion: ", action_label_style),
        Span::styled(action_text, action_text_style),
    ];
    let separator_style = if kind.is_inactive() {
        gray
    } else {
        Style::default()
    };
    let separator_spans = vec![Span::styled("  |  ", separator_style)];
    let mode_spans = vec![
        Span::styled("M", mode_key_style),
        Span::styled("ode: ", mode_label_style),
        Span::styled(mode_text, mode_text_style),
    ];

    // Protect: N/A where Enter converts nothing
    let protect_applicable = state.protect_applicable();
    let protect_clickable = !busy && protect_applicable;
    let protect_spans = if protect_applicable {
        let (value, value_style) = if state.protect {
            ("On", bold_fg(Color::Green))
        } else {
            ("Off", bold_fg(Color::Red))
        };
        vec![
            Span::styled("P", key_style()),
            Span::styled("rotect: ", label_style()),
            Span::styled(value, value_style),
        ]
    } else {
        vec![
            Span::styled("Protect: ", gray),
            Span::styled("N/A", gray_italic),
        ]
    };

    // While a conversion runs the options cannot be changed: all of them gray.
    let dim = |spans: Vec<Span<'static>>| -> Vec<Span<'static>> {
        if busy {
            spans.into_iter().map(|s| s.style(dimmed_style())).collect()
        } else {
            spans
        }
    };
    let (action_spans, separator_spans, mode_spans, protect_spans) = (
        dim(action_spans),
        dim(separator_spans),
        dim(mode_spans),
        dim(protect_spans),
    );

    let option_items: Vec<(Vec<Span>, Option<KeyCode>)> = vec![
        (
            action_spans,
            if action_clickable {
                Some(KeyCode::Char('t'))
            } else {
                None
            },
        ),
        (separator_spans.clone(), None),
        (
            mode_spans,
            if mode_clickable {
                Some(KeyCode::Char('m'))
            } else {
                None
            },
        ),
        (separator_spans, None),
        (
            protect_spans,
            if protect_clickable {
                Some(KeyCode::Char('p'))
            } else {
                None
            },
        ),
    ];

    // Row 1: a running conversion, or the protect notice (if any); row 2: options.
    // The area is 2 lines high, or none on a small terminal: then neither is drawn
    // (the shortcut bar is drawn there).
    let notice = match &state.converting {
        _ if options_area.height < 2 => None,
        Some(job) => {
            // The name is cut to keep the seconds in view.
            let prefix = "◐ Converting ";
            let suffix = format!("… {}s", job.started.elapsed().as_secs());
            let room =
                usize::from(options_area.width).saturating_sub(prefix.width() + suffix.width());
            let name = text_util::truncate_end(&job.name, room);
            Some((format!("{prefix}{name}{suffix}"), false))
        }
        None => state.protect_notice(usize::from(options_area.width)),
    };
    if let Some((message, danger)) = notice {
        let style = if danger {
            bold_fg(Color::Red)
        } else {
            Style::default().fg(Color::Yellow)
        };
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(message, style)))
                .alignment(ratatui::layout::Alignment::Center),
            Rect::new(options_area.x, options_area.y, options_area.width, 1),
        );
    }
    let options_row = Rect {
        y: options_area.bottom().saturating_sub(1),
        height: options_area.height.min(1),
        ..options_area
    };
    render_centered_options(option_items, options_row, f, mouse);
}
