use crate::tui::text_util;
use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Cell, Paragraph, Row, Table, Wrap},
};

/// Spaces between table columns, shared by both Config tables.
const COLUMN_SPACING: u16 = 3;

const ACTION_HEADER: &str = "Action";

/// Column widths for the watch paths table. The Action column fits the
/// longest action label present, so short labels do not leave a wide gap.
fn paths_table_widths(entries: &[PathEntry]) -> [Constraint; 4] {
    let action_width = entries
        .iter()
        .map(|e| e.action.as_str().len())
        .chain([ACTION_HEADER.len()])
        .max()
        .unwrap_or_default() as u16;
    [
        Constraint::Length(3),
        Constraint::Min(20),
        Constraint::Length(action_width),
        Constraint::Length(11),
    ]
}

const PROTECT_TABLE_WIDTHS: [Constraint; 3] = [
    Constraint::Min(20),
    Constraint::Length(4),
    Constraint::Length(11),
];

use crate::tui::app::events::MouseState;
use crate::tui::component::SharedState;
use crate::tui::shortcuts::{ShortcutBlock, gap, shortcut, shortcut_bracketed, space};
use crate::tui::styles::{bold_fg, inactive_style, key_style};
use crate::tui::tabs::config::modal::render::render_add_modal;
use crate::tui::tabs::config::pattern_modal::render::render_pattern_modal;
use crate::tui::tabs::config::state::{ConfigState, ConfigView};

use nfd2nfc_core::config::{PathAction, PathEntry, PathStatus};
use nfd2nfc_core::protect::{PatternKind, PatternStatus, ProtectPattern};
use nfd2nfc_core::utils::abbreviate_home_path;
use std::path::Path;

const PROTECT_SUFFIX: &str =
    "never renamed by the watcher, or by Browser/CLI conversion while Protect is on.";

/// Whether the entry's folder name, as written and as found, has nothing to compose.
fn own_name_is_composed(entry: &PathEntry) -> bool {
    let name_is_composed = |path: &Path| {
        path.file_name()
            .is_none_or(|n| nfd2nfc_core::is_composed(&n.to_string_lossy()))
    };
    name_is_composed(Path::new(&entry.raw))
        && entry.canonical.as_deref().is_none_or(name_is_composed)
}

fn path_description(idx: usize, entries: &[PathEntry]) -> String {
    let entry = &entries[idx];
    let desc = match &entry.status {
        PathStatus::Active => {
            let mut desc = match entry.action {
                PathAction::Watch => {
                    "Converts NFD names to NFC in this folder and all its subfolders.".to_string()
                }
                PathAction::WatchTopLevel => {
                    "Converts NFD names to NFC directly in this folder, not in its subfolders."
                        .to_string()
                }
                PathAction::Exclude => {
                    "The watcher leaves this folder, its own name and everything inside it unchanged."
                        .to_string()
                }
            };
            // Said only where it shows: a watched folder whose own name has
            // decomposed parts.
            if entry.action.is_watch() && !own_name_is_composed(entry) {
                desc.push_str(" This folder's own name is not converted.");
            }
            match (entry.other_volume_in, entry.overrides) {
                (Some(p), _) => format!(
                    "On another volume inside #{}, so it is watched on its own. {}",
                    p + 1,
                    desc
                ),
                (None, Some(p))
                    if entry.action.is_watch() && entries[p].action == PathAction::Watch =>
                {
                    format!(
                        "Re-includes a protected location under #{}. {}",
                        p + 1,
                        desc
                    )
                }
                (None, Some(p)) => format!("Overrides #{}. {}", p + 1, desc),
                (None, None) => desc,
            }
        }
        PathStatus::Redundant(n) => {
            format!("Already covered by #{}. This rule is not applied.", n + 1)
        }
        PathStatus::Duplicate(n) => {
            format!("Same path as #{}. This rule is not applied.", n + 1)
        }
        // An absolute exclude without a usable folder still applies, as a path rule.
        PathStatus::NotFound if entry.missing_path.is_some() => {
            "Path not found. Still excluded: applies if it is created later.".to_string()
        }
        PathStatus::NotADirectory if entry.missing_path.is_some() => {
            "Not a directory. Still excluded as a path.".to_string()
        }
        PathStatus::PermissionDenied if entry.missing_path.is_some() => {
            "Permission denied. Still excluded.".to_string()
        }
        PathStatus::NotFound => "Path not found. This rule is not applied.".to_string(),
        PathStatus::NotADirectory => "Not a directory. This rule is not applied.".to_string(),
        PathStatus::PermissionDenied => "Permission denied. This rule is not applied.".to_string(),
    };
    format!("{}\n{}", entry.raw, desc)
}

fn pattern_description(p: &ProtectPattern) -> String {
    let desc = match (p.kind, &p.status) {
        (_, PatternStatus::Invalid(e)) => format!("Invalid pattern: {}. It is not applied.", e),
        (_, PatternStatus::Duplicate) => {
            "Same as another pattern. This pattern is not applied.".to_string()
        }
        (Some(PatternKind::Path), PatternStatus::NotFound) => format!(
            "Path does not exist. Protection applies if it is created later. This folder and everything inside it are {}",
            PROTECT_SUFFIX
        ),
        (Some(PatternKind::Path), _) => format!(
            "Path pattern. This folder and everything inside it are {}",
            PROTECT_SUFFIX
        ),
        _ => format!(
            "Name pattern. Items with a matching name, and everything inside them, are {}",
            PROTECT_SUFFIX
        ),
    };
    format!("{}\n{}", p.raw, desc)
}

fn unsaved_span() -> Span<'static> {
    Span::styled(
        " [unsaved]",
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::ITALIC),
    )
}

/// Title with the two view names; the selected one is highlighted.
fn title_items(state: &ConfigState, register: bool) -> Vec<(Vec<Span<'static>>, Option<KeyCode>)> {
    let view_item = |view: ConfigView, key: &'static str, rest: &'static str, changed: bool| {
        let style = if state.view == view {
            bold_fg(Color::LightCyan)
        } else {
            inactive_style()
        };
        let mut spans = vec![Span::styled(key, key_style()), Span::styled(rest, style)];
        if changed {
            spans.push(unsaved_span());
        }
        let code = KeyCode::Char(key.to_ascii_lowercase().chars().next().unwrap_or(' '));
        (spans, if register { Some(code) } else { None })
    };
    vec![
        space(),
        view_item(ConfigView::Paths, "W", "atch paths", state.paths_changed),
        (
            vec![Span::styled(" │ ", Style::default().fg(Color::Gray))],
            None,
        ),
        view_item(
            ConfigView::Protect,
            "P",
            "rotect patterns",
            state.protect_changed,
        ),
        space(),
    ]
}

/// Split `inner` into a table area and an optional description box sized to the text.
fn split_with_description(inner: Rect, description: Option<&str>) -> (Rect, Option<Rect>) {
    let Some(desc_text) = description else {
        return (inner, None);
    };
    let line_count = text_util::wrapped_height(desc_text, inner.width.saturating_sub(2), false);
    let box_height = (line_count + 2).min(inner.height.saturating_sub(3));

    if box_height >= 3 && inner.height > box_height + 2 {
        let chunks =
            Layout::vertical([Constraint::Min(0), Constraint::Length(box_height)]).split(inner);
        (chunks[0], Some(chunks[1]))
    } else {
        (inner, None)
    }
}

fn render_description(f: &mut Frame, area: Rect, text: String) {
    let desc_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Black));
    let desc_paragraph = Paragraph::new(text)
        .style(Style::default().fg(Color::Gray))
        .wrap(Wrap { trim: false })
        .block(desc_block);
    f.render_widget(desc_paragraph, area);
}

fn header_cell(text: &'static str) -> Cell<'static> {
    Cell::from(text).style(Style::default().fg(Color::Cyan))
}

pub fn render(
    state: &mut ConfigState,
    f: &mut Frame,
    area: Rect,
    _shared: &SharedState,
    mouse: &mut MouseState,
) {
    // Register click areas only when no modal is shown
    let register = !state.any_modal_open();
    let reg =
        |(spans, code): (Vec<Span<'static>>, Option<KeyCode>)| (spans, code.filter(|_| register));
    let protect = state.view == ConfigView::Protect;

    let mut items: Vec<(Vec<Span>, Option<KeyCode>)> =
        vec![space(), reg(shortcut("A", "dd", KeyCode::Char('a'))), gap()];
    if protect {
        items.extend([reg(shortcut("E", "dit", KeyCode::Char('e'))), gap()]);
    }
    items.extend([reg(shortcut("D", "elete", KeyCode::Char('d'))), gap()]);
    if protect {
        items.extend([
            reg(shortcut("R", "estore defaults", KeyCode::Char('r'))),
            gap(),
        ]);
    }
    if state.current_changed() {
        items.extend([
            reg(shortcut("S", "ave", KeyCode::Char('s'))),
            gap(),
            reg(shortcut_bracketed("⎋", "Cancel", KeyCode::Esc)),
            gap(),
        ]);
    }
    items.extend([reg(shortcut("Q", "uit", KeyCode::Char('q'))), space()]);

    let inner = ShortcutBlock::new(Line::default())
        .title_items(title_items(state, register))
        .items(items)
        .render(f, area, mouse);

    match state.view {
        ConfigView::Paths => render_paths(state, f, inner, mouse, register),
        ConfigView::Protect => render_protect(state, f, inner),
    }

    if state.modal.show {
        render_add_modal(&mut state.modal, f, area, mouse);
    }
    if state.pattern_modal.show {
        render_pattern_modal(&mut state.pattern_modal, &state.config, f, mouse);
    }
}

/// Remember where table data rows are drawn (below the header row and its margin).
fn record_table_rows(state: &mut ConfigState, table_area: Rect) {
    state.table_rows = Rect {
        y: table_area.y.saturating_add(2),
        height: table_area.height.saturating_sub(2),
        ..table_area
    };
}

fn render_paths(
    state: &mut ConfigState,
    f: &mut Frame,
    inner: Rect,
    mouse: &mut MouseState,
    register: bool,
) {
    let description = state
        .table_state
        .selected()
        .filter(|&i| i < state.config.paths.len())
        .map(|i| text_util::screen_text(&path_description(i, &state.config.paths)));
    let (table_area, desc_area) = split_with_description(inner, description.as_deref());
    record_table_rows(state, table_area);

    let rows: Vec<Row> = state
        .config
        .paths
        .iter()
        .enumerate()
        .map(|(idx, entry)| {
            // An exclude without a usable folder still applies (see `missing_path`).
            let still_excluded = entry.missing_path.is_some();
            let applies = matches!(entry.status, PathStatus::Active) || still_excluded;
            let abbreviated = text_util::screen_text(&abbreviate_home_path(Path::new(&entry.raw)));
            let path_cell = if applies {
                Cell::from(abbreviated)
            } else {
                Cell::from(Line::from(Span::styled(
                    abbreviated,
                    Style::default()
                        .fg(Color::Gray)
                        .add_modifier(Modifier::CROSSED_OUT),
                )))
            };
            let action_style = if entry.action == PathAction::Exclude {
                Style::default().fg(Color::Yellow)
            } else {
                Style::default()
            };

            Row::new(vec![
                Cell::from(format!("{}", idx + 1)),
                path_cell,
                Cell::from(entry.action.as_str()).style(action_style),
                if still_excluded {
                    Cell::from(format!("! {}", entry.status.as_str()))
                        .style(Style::default().fg(Color::Yellow))
                } else {
                    Cell::from(format!(
                        "{} {}",
                        entry.status.symbol(),
                        entry.status.as_str()
                    ))
                },
            ])
        })
        .collect();

    let header_cells = vec![
        header_cell("#"),
        header_cell("Path"),
        Cell::from(Line::from(vec![
            Span::styled("Ac", Style::default().fg(Color::Cyan)),
            Span::styled("t", key_style()),
            Span::styled("ion", Style::default().fg(Color::Cyan)),
        ])),
        header_cell("Status"),
    ];

    let widths = paths_table_widths(&state.config.paths);
    let table = Table::new(rows, widths)
        .column_spacing(COLUMN_SPACING)
        .header(Row::new(header_cells).bottom_margin(1))
        .block(Block::default().borders(Borders::NONE))
        .row_highlight_style(Style::default().bg(Color::DarkGray));

    f.render_stateful_widget(table, table_area, &mut state.table_state);

    // Clicking the Action header cycles the action ('t' key): only where the header
    // is drawn, within its column (narrow on a small terminal).
    if register && table_area.height > 0 {
        let col_rects = Layout::horizontal(widths)
            .spacing(COLUMN_SPACING)
            .split(table_area);
        let width = (ACTION_HEADER.len() as u16).min(col_rects[2].width);
        if width > 0 {
            mouse.add(
                Rect::new(col_rects[2].x, table_area.y, width, 1),
                KeyCode::Char('t'),
            );
        }
    }

    if let (Some(text), Some(area)) = (description, desc_area) {
        render_description(f, area, text);
    }
}

fn render_protect(state: &mut ConfigState, f: &mut Frame, inner: Rect) {
    let description = state
        .protect_table_state
        .selected()
        .and_then(|i| state.config.protect.get(i))
        .map(|p| text_util::screen_text(&pattern_description(p)));
    let (table_area, desc_area) = split_with_description(inner, description.as_deref());
    record_table_rows(state, table_area);

    let rows: Vec<Row> = state
        .config
        .protect
        .iter()
        .map(|p| {
            let (pattern_style, status_style) = match p.status {
                PatternStatus::Active => (Style::default(), Style::default()),
                PatternStatus::NotFound => (Style::default(), Style::default().fg(Color::Yellow)),
                PatternStatus::Duplicate => (
                    Style::default()
                        .fg(Color::Gray)
                        .add_modifier(Modifier::CROSSED_OUT),
                    Style::default().fg(Color::Gray),
                ),
                PatternStatus::Invalid(_) => (
                    Style::default()
                        .fg(Color::Gray)
                        .add_modifier(Modifier::CROSSED_OUT),
                    Style::default().fg(Color::Red),
                ),
            };
            Row::new(vec![
                Cell::from(Line::from(Span::styled(
                    text_util::screen_text(&p.raw),
                    pattern_style,
                ))),
                Cell::from(p.valid_kind().map(|k| k.label()).unwrap_or("-")),
                Cell::from(format!("{} {}", p.status.symbol(), p.status.as_str()))
                    .style(status_style),
            ])
        })
        .collect();

    let header_cells = vec![
        header_cell("Pattern"),
        header_cell("Type"),
        header_cell("Status"),
    ];

    let table = Table::new(rows, PROTECT_TABLE_WIDTHS)
        .column_spacing(COLUMN_SPACING)
        .header(Row::new(header_cells).bottom_margin(1))
        .block(Block::default().borders(Borders::NONE))
        .row_highlight_style(Style::default().bg(Color::DarkGray));

    f.render_stateful_widget(table, table_area, &mut state.protect_table_state);

    if let (Some(text), Some(area)) = (description, desc_area) {
        render_description(f, area, text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::tabs::Tab;
    use nfd2nfc_core::config::Config;
    use ratatui::{Terminal, backend::TestBackend};

    fn shared() -> SharedState {
        SharedState {
            watcher_running: false,
            watcher_waiting: false,
            watcher_stream_down: false,
            watcher_not_responding: false,
            pending_operation: None,
            current_tab: Tab::Config,
        }
    }

    fn draw(state: &mut ConfigState) -> String {
        draw_at(state, 80, 24)
    }

    fn draw_at(state: &mut ConfigState, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut mouse = MouseState::default();
        terminal
            .draw(|f| render(state, f, f.area(), &shared(), &mut mouse))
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
    fn renders_both_views_and_pattern_modal() {
        let mut state = ConfigState::from_config(Config::default());

        let paths = draw(&mut state);
        assert!(
            paths.contains("Watch paths │ Protect patterns"),
            "{}",
            paths
        );
        assert!(paths.contains("Action"));

        // Columns are separated by three spaces in both tables.
        state.config.paths.push(PathEntry::new(
            std::path::PathBuf::from("/tmp"),
            PathAction::Watch,
        ));
        let paths = draw(&mut state);
        assert!(paths.contains("Action   Status"), "{}", paths);

        state.switch_view(ConfigView::Protect);
        let protect = draw(&mut state);
        assert!(protect.contains("*.app"), "{}", protect);
        assert!(protect.contains("Type   Status"), "{}", protect);
        assert!(protect.contains("Name   ✓ Active"), "{}", protect);
        assert!(protect.contains("Restore defaults"));

        state.restore_default_patterns();
        let changed = draw(&mut state);
        assert!(
            changed.contains("Protect patterns [unsaved]"),
            "{}",
            changed
        );
        assert!(!changed.contains("Watch paths [unsaved]"));

        state.pattern_modal.open_add();
        for c in "foo/bar".chars() {
            state.pattern_modal.input.handle_key(KeyCode::Char(c));
        }
        let modal = draw(&mut state);
        assert!(modal.contains("Add protect pattern"), "{}", modal);
        assert!(modal.contains("Paths must start with / or ~/"), "{}", modal);

        // A name pattern ending with `/` is refused; one of stars alone warns.
        for (input, line) in [
            ("build/", Some("Name patterns cannot end with /")),
            ("*/", Some("Name patterns cannot end with /")),
            ("*", Some("Matches every item")),
            ("**", Some("Matches every item")),
            ("*.app", None),
        ] {
            state.pattern_modal.open_add();
            for c in input.chars() {
                state.pattern_modal.input.handle_key(KeyCode::Char(c));
            }
            let modal = draw(&mut state);
            for shown in ["Name patterns cannot end with /", "Matches every item"] {
                assert_eq!(
                    modal.contains(shown),
                    line == Some(shown),
                    "{input}: {modal}"
                );
            }
        }

        let raw = state.config.protect[0].raw.clone();
        state.pattern_modal.open_edit(0, &raw);
        let edit = draw(&mut state);
        assert!(edit.contains("[↵]Update"), "{}", edit);
    }

    #[test]
    fn clicks_hit_the_drawn_rows() {
        use crate::tui::tabs::config::events::handle_mouse_click;

        let mut state = ConfigState::from_config(Config::default());
        state.switch_view(ConfigView::Protect);
        let out = draw(&mut state);
        let rows = state.table_rows;
        let first = &state.config.protect[0].raw;
        let line = out.lines().nth(rows.y as usize).unwrap();
        assert!(line.contains(first.as_str()), "{out}");

        state.protect_table_state.select(Some(2));
        // The header row and the box border are not rows.
        handle_mouse_click(&mut state, rows.x + 1, rows.y - 2);
        handle_mouse_click(&mut state, rows.x - 1, rows.y);
        assert_eq!(state.protect_table_state.selected(), Some(2));
        // The first data row is item 0.
        handle_mouse_click(&mut state, rows.x + 1, rows.y);
        assert_eq!(state.protect_table_state.selected(), Some(0));
    }

    #[test]
    fn add_path_box_shows_a_long_path() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("p");
        let child = parent.join(format!("{}TAIL", "x".repeat(20)));
        std::fs::create_dir_all(&child).unwrap();
        let mut state = ConfigState::from_config(Config::default());
        state.modal.show = true;
        state.modal.browser.enter_directory(&parent);
        state.modal.browser.list_state.select(Some(1));
        let shown = abbreviate_home_path(&child.canonicalize().unwrap());
        // A width at which the selected path needs two lines (modal border and
        // path box border on each side).
        let width = (40..200)
            .find(|&w| {
                let inner = crate::tui::tabs::config::modal::modal_area(Rect::new(0, 0, w, 24))
                    .width
                    .saturating_sub(4);
                text_util::wrapped_height(&shown, inner, false) == 2
            })
            .expect("no width with two lines");
        let out = draw_at(&mut state, width, 24);
        // In the path box and in the list.
        assert_eq!(out.matches("TAIL").count(), 2, "{out}");
    }

    /// A watched folder's own name is mentioned only where it has decomposed parts.
    #[test]
    fn the_own_name_note_shows_only_for_a_decomposed_name() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain");
        let decomposed = dir.path().join("\u{1100}\u{1161}");
        std::fs::create_dir(&plain).unwrap();
        std::fs::create_dir(&decomposed).unwrap();
        let mut config = Config::default();
        config.paths.push(PathEntry::new(plain, PathAction::Watch));
        config
            .paths
            .push(PathEntry::new(decomposed, PathAction::WatchTopLevel));
        config.refresh_statuses();
        let note = "This folder's own name is not converted.";
        let descriptions: Vec<String> = (0..config.paths.len())
            .map(|i| path_description(i, &config.paths))
            .collect();
        for (entry, desc) in config.paths.iter().zip(&descriptions) {
            assert_eq!(
                desc.contains(note),
                entry.raw.ends_with("\u{1161}"),
                "{desc}"
            );
        }
    }

    #[test]
    fn an_absolute_exclude_without_its_folder_still_applies() {
        let dir = tempfile::tempdir().unwrap();
        let absolute = dir.path().join("missing");
        let mut state = ConfigState::from_config(Config::default());
        state
            .config
            .paths
            .push(PathEntry::new(absolute.clone(), PathAction::Exclude));
        state.config.paths.push(PathEntry::new(
            std::path::PathBuf::from("rel/missing"),
            PathAction::Exclude,
        ));
        state.config.refresh_statuses();
        let index = |state: &ConfigState, raw: &str| {
            state
                .config
                .paths
                .iter()
                .position(|e| e.raw == raw)
                .unwrap()
        };
        // The drawn text, and whether the entry's row is struck through.
        let shown = |state: &mut ConfigState, raw: &str| {
            let idx = index(state, raw);
            state.table_state.select(Some(idx));
            let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
            let mut mouse = MouseState::default();
            terminal
                .draw(|f| render(state, f, f.area(), &shared(), &mut mouse))
                .unwrap();
            let buffer = terminal.backend().buffer().clone();
            let row = state.table_rows.y + idx as u16;
            let crossed = (0..buffer.area.width)
                .any(|x| buffer[(x, row)].modifier.contains(Modifier::CROSSED_OUT));
            // The status cell: its symbol (two columns before "Not found") and whether
            // it is yellow.
            let cells: Vec<&str> = (0..buffer.area.width)
                .map(|x| buffer[(x, row)].symbol())
                .collect();
            let status = (2..cells.len().saturating_sub(8))
                .find(|&x| cells[x..x + 9].concat() == "Not found")
                .map(|x| {
                    let cell = &buffer[(x as u16 - 2, row)];
                    (cell.symbol().to_string(), cell.fg == Color::Yellow)
                });
            let mut out = String::new();
            for y in 0..buffer.area.height {
                for x in 0..buffer.area.width {
                    out.push_str(buffer[(x, y)].symbol());
                }
                out.push('\n');
            }
            (out, crossed, status)
        };

        let (out, crossed, status) = shown(&mut state, &absolute.to_string_lossy());
        assert!(out.contains("Still excluded"), "{out}");
        assert!(!crossed, "{out}");
        assert_eq!(status, Some(("!".to_string(), true)), "{out}");

        let (out, crossed, status) = shown(&mut state, "rel/missing");
        assert!(out.contains("This rule is not applied."), "{out}");
        assert!(crossed, "{out}");
        assert_eq!(status, Some(("✗".to_string(), false)), "{out}");
    }

    #[test]
    fn add_path_modal_clicks_stay_in_the_modal() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = ConfigState::from_config(Config::default());
        state.modal.show = true;
        state.modal.browser.enter_directory(dir.path());
        let (width, height) = (30, 24);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut mouse = MouseState::default();
        terminal
            .draw(|f| render(&mut state, f, f.area(), &shared(), &mut mouse))
            .unwrap();
        let modal = crate::tui::tabs::config::modal::modal_area(Rect::new(0, 0, width, height));
        let outside = (0..width)
            .flat_map(|x| (0..height).map(move |y| (x, y)))
            .filter(|&(x, y)| !modal.contains(ratatui::layout::Position { x, y }));
        for (x, y) in outside {
            assert_eq!(mouse.key_at(x, y), None, "({x}, {y})");
        }
    }

    #[test]
    fn action_header_click_stays_in_its_column() {
        let mut state = ConfigState::from_config(Config::default());
        state.config.paths.push(PathEntry::new(
            std::path::PathBuf::from("/tmp"),
            PathAction::WatchTopLevel,
        ));
        let action_cells = |state: &mut ConfigState, width: u16, height: u16| {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut mouse = MouseState::default();
            terminal
                .draw(|f| render(state, f, f.area(), &shared(), &mut mouse))
                .unwrap();
            (0..width)
                .flat_map(|x| (0..height).map(move |y| (x, y)))
                .filter(|&(x, y)| mouse.key_at(x, y) == Some(KeyCode::Char('t')))
                .count()
        };
        // The table is 40 wide: the Action column gets 4 columns.
        assert_eq!(action_cells(&mut state, 42, 24), 4);
        assert_eq!(action_cells(&mut state, 80, 24), ACTION_HEADER.len());
        // No room for the table: no header to click.
        assert_eq!(action_cells(&mut state, 80, 2), 0);
    }

    #[test]
    fn description_box_fits_its_wrapped_text() {
        let mut state = ConfigState::from_config(Config::default());
        state.switch_view(ConfigView::Protect);
        let idx = state.config.protect.iter().position(|p| p.raw == "*.app");
        state.protect_table_state.select(idx);
        // At this width the text needs one line more than its length suggests; the
        // last word ("on.") is on that line.
        let out = draw_at(&mut state, 82, 24);
        assert!(out.contains("on."), "{out}");
    }

    #[test]
    fn double_click_edits_the_pattern_the_first_click_selected() {
        use crate::tui::tabs::config::events::{handle_double_click, handle_mouse_click};
        use nfd2nfc_core::protect::ProtectPattern;

        // A duplicate (short description) and missing paths (long description): the
        // description box grows when a missing path gets selected.
        let mut raws = vec!["/zz-missing-01".to_string()];
        raws.extend((1..=20).map(|i| format!("/zz-missing-{i:02}")));
        let config = Config {
            paths: Vec::new(),
            protect: raws.iter().map(|r| ProtectPattern::new(r)).collect(),
        };
        let mut moved = 0;
        for width in [40, 50, 60] {
            for height in 12..=24 {
                let mut state = ConfigState::from_config(config.clone());
                state.config.refresh_statuses();
                state.switch_view(ConfigView::Protect);
                state.protect_table_state.select(Some(1));
                draw_at(&mut state, width, height);
                // The last visible row.
                let rows = state.table_rows;
                if rows.height == 0 {
                    continue;
                }
                let (x, y) = (rows.x + 1, rows.bottom() - 1);
                let idx = state.protect_table_state.offset() + rows.height as usize - 1;

                handle_mouse_click(&mut state, x, y);
                assert_eq!(state.protect_table_state.selected(), Some(idx));
                draw_at(&mut state, width, height);
                // The table may have shrunk and scrolled: another row, or none, is
                // under the pointer now.
                let rows = state.table_rows;
                let under = state.protect_table_state.offset() + (y - rows.y) as usize;
                if y >= rows.bottom() || under != idx {
                    moved += 1;
                }
                handle_double_click(&mut state, x, y);
                assert!(state.pattern_modal.show, "{width}x{height}");
                assert_eq!(state.pattern_modal.editing, Some(idx), "{width}x{height}");
            }
        }
        assert!(moved > 0, "no case where the table moved under the pointer");
    }
}
