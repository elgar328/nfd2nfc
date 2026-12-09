use std::sync::mpsc;
use std::time::Instant;

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use ratatui::text::Span;
use unicode_width::UnicodeWidthStr;

use crate::daemon_controller;
use crate::tui::app::state::{App, PendingWatcherOperation};
use crate::tui::component::{Action, ScrollDirection, TabComponent};
use crate::tui::tabs::Tab;
use crate::tui::terminal;

pub enum ClickResult {
    DoubleClick,
    AreaAction(KeyCode),
    /// A quick second click on a shortcut that is not repeated (see `repeats_on_click`).
    Ignored,
    PassThrough,
}

/// Represents a clickable area with its associated key action
#[derive(Debug, Clone)]
pub struct ClickableArea {
    pub rect: Rect,
    pub action: KeyCode,
    /// The text drawn where the area is, when registered with it (tests).
    #[cfg(test)]
    pub label: Option<String>,
}

/// Double-click threshold in milliseconds
const DOUBLE_CLICK_THRESHOLD_MS: u128 = 300;

/// Unified mouse state: click areas and double-click detection
#[derive(Default)]
pub struct MouseState {
    areas: Vec<ClickableArea>,
    /// The last click outside any area, for double-click detection.
    last_click: Option<(u16, u16, Instant)>,
    /// The key and time of the last click on a shortcut area, to tell a quick second
    /// click on it (cleared by a click outside every area). By key, not by place: a
    /// shortcut that changes its label (Mode, Protect, Action) moves or resizes its
    /// area in the redraw between the clicks.
    last_area_click: Option<(KeyCode, Instant)>,
}

/// Whether a quick second click on a shortcut repeats it: only for moving through a
/// list or the folders (the arrows of "[←↑↓→]Navigate", paging). Others (delete,
/// cycle, save, …) are ignored, as a double-click would otherwise do them twice.
fn repeats_on_click(key: KeyCode) -> bool {
    matches!(
        key,
        KeyCode::Up
            | KeyCode::Down
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Home
            | KeyCode::End
    )
}

fn within_double_click(since: Instant, now: Instant) -> bool {
    now.duration_since(since).as_millis() < DOUBLE_CLICK_THRESHOLD_MS
}

impl MouseState {
    pub fn clear(&mut self) {
        self.areas.clear();
    }

    pub fn add(&mut self, rect: Rect, action: KeyCode) {
        self.areas.push(ClickableArea {
            rect,
            action,
            #[cfg(test)]
            label: None,
        });
    }

    /// Assert that no two areas overlap and that each area registered with its text
    /// shows that text in `buffer` (nothing drawn over it, nothing beyond it).
    #[cfg(test)]
    pub fn assert_areas_match(&self, buffer: &ratatui::buffer::Buffer) {
        for (i, a) in self.areas.iter().enumerate() {
            for b in &self.areas[i + 1..] {
                assert!(
                    !a.rect.intersects(b.rect),
                    "{:?} and {:?} overlap",
                    a.action,
                    b.action
                );
            }
            assert_eq!(a.rect.intersection(buffer.area), a.rect, "{a:?} off screen");
            let Some(label) = &a.label else {
                continue;
            };
            let mut shown = String::new();
            let mut skip = 0;
            for x in a.rect.left()..a.rect.right() {
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                let symbol = buffer[(x, a.rect.y)].symbol();
                skip = symbol.width().saturating_sub(1);
                shown.push_str(symbol);
            }
            assert_eq!(&shown, label, "{a:?}");
        }
    }

    fn area_at(&self, x: u16, y: u16) -> Option<&ClickableArea> {
        let pos = Position { x, y };
        self.areas.iter().find(|area| area.rect.contains(pos))
    }

    /// The key of the area at a position (tests).
    #[cfg(test)]
    pub fn key_at(&self, x: u16, y: u16) -> Option<KeyCode> {
        self.area_at(x, y).map(|area| area.action)
    }

    /// Records a click and returns whether it forms a double-click with the previous one.
    fn detect_double_click(&mut self, x: u16, y: u16, now: Instant) -> bool {
        let is_double = self
            .last_click
            .is_some_and(|(lx, ly, lt)| lx == x && ly == y && within_double_click(lt, now));

        self.last_click = if is_double { None } else { Some((x, y, now)) };
        is_double
    }

    /// Register click areas for (spans, optional key) items laid out from `start_x` on
    /// row `y`, cut to `clip` (what is drawn) so nothing outside it reacts to a click.
    /// Returns the flattened spans for rendering.
    pub fn add_shortcuts_within<'a>(
        &mut self,
        items: Vec<(Vec<Span<'a>>, Option<KeyCode>)>,
        start_x: u16,
        y: u16,
        clip: Rect,
    ) -> Vec<Span<'a>> {
        let mut x = start_x;
        let mut all_spans = Vec::new();
        for (spans, key) in items {
            let width: u16 = spans.iter().map(|s| s.content.width() as u16).sum();
            let rect = Rect::new(x, y, width, 1).intersection(clip);
            if let Some(key) = key
                && !rect.is_empty()
            {
                self.add(rect, key);
                #[cfg(test)]
                if let Some(area) = self.areas.last_mut() {
                    area.label = Some(text_within(&spans, rect.x - x, rect.width));
                }
            }
            x += width;
            all_spans.extend(spans);
        }
        all_spans
    }

    /// Shortcut areas come first, so clicking one twice quickly is not taken for a
    /// double-click elsewhere.
    pub fn resolve_click(&mut self, x: u16, y: u16) -> ClickResult {
        self.resolve_click_at(x, y, Instant::now())
    }

    fn resolve_click_at(&mut self, x: u16, y: u16, now: Instant) -> ClickResult {
        if let Some(area) = self.area_at(x, y).cloned() {
            let again = self
                .last_area_click
                .is_some_and(|(key, t)| key == area.action && within_double_click(t, now));
            self.last_click = None;
            if again && !repeats_on_click(area.action) {
                // Not recorded: the time counts from the click that acted, so steady
                // clicks still act every other time at most.
                return ClickResult::Ignored;
            }
            self.last_area_click = Some((area.action, now));
            return ClickResult::AreaAction(area.action);
        }
        self.last_area_click = None;
        if self.detect_double_click(x, y, now) {
            ClickResult::DoubleClick
        } else {
            ClickResult::PassThrough
        }
    }
}

/// The characters of `spans` from column `skip` within `width` columns (tests).
#[cfg(test)]
fn text_within(spans: &[Span], skip: u16, width: u16) -> String {
    let (start, end) = (usize::from(skip), usize::from(skip) + usize::from(width));
    let mut col = 0;
    let mut out = String::new();
    for c in spans.iter().flat_map(|s| s.content.chars()) {
        let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if col >= start && col + w <= end {
            out.push(c);
        }
        col += w;
    }
    out
}

// ─────────────────────────────────────────────────────────────
// Common key handling
// ─────────────────────────────────────────────────────────────

/// Handles common keys shared across all tabs (quit, tab switch, number keys).
/// Returns Some(Action) if a common key was handled.
fn handle_common_key(key: KeyCode) -> Option<Action> {
    if let Some(tab) = Tab::from_key(key) {
        return Some(Action::SelectTab(tab));
    }
    match key {
        KeyCode::Char('q') => Some(Action::Quit),
        KeyCode::Tab => Some(Action::NextTab),
        KeyCode::BackTab => Some(Action::PreviousTab),
        _ => None,
    }
}

// ─────────────────────────────────────────────────────────────
// Event handling
// ─────────────────────────────────────────────────────────────

pub fn handle_event(
    app: &mut App,
    maybe_event: Option<Result<Event, std::io::Error>>,
) -> Result<(), std::io::Error> {
    match maybe_event {
        Some(Ok(Event::Key(key))) if key.kind != KeyEventKind::Release => match key_input(key) {
            KeyInput::Quit => process_action(app, Action::Quit),
            KeyInput::Key(code) => handle_key(app, code),
            KeyInput::Ignore => {}
        },
        Some(Ok(Event::Mouse(mouse))) => handle_mouse(app, mouse),
        Some(Err(e)) => return Err(e),
        _ => {}
    }
    Ok(())
}

/// Whether handling `event` can change the screen, so that a draw must follow. What
/// `handle_event` leaves alone changes nothing: mouse moves, drags and button releases
/// (the terminal reports every move while the mouse is captured), key releases and
/// ignored chords. Anything else draws, a resize too (the draw takes the new size).
pub fn redraws(event: &Event) -> bool {
    match event {
        Event::Key(key) => key.kind != KeyEventKind::Release && key_input(*key) != KeyInput::Ignore,
        // As handled by `handle_mouse`.
        Event::Mouse(mouse) => matches!(
            mouse.kind,
            MouseEventKind::Down(MouseButton::Left)
                | MouseEventKind::ScrollUp
                | MouseEventKind::ScrollDown
        ),
        _ => true,
    }
}

/// What a key press means before the tabs see it.
#[derive(Debug, PartialEq, Eq)]
enum KeyInput {
    /// Ctrl+C: quit (waiting for running work, like `q`).
    Quit,
    /// Another chord with Ctrl, Alt, Cmd or Meta: no shortcut uses one, and it must
    /// not act as the plain key (Ctrl+D deleting, Ctrl+U typing "u").
    Ignore,
    Key(KeyCode),
}

fn key_input(key: KeyEvent) -> KeyInput {
    let chord = KeyModifiers::CONTROL
        | KeyModifiers::ALT
        | KeyModifiers::SUPER
        | KeyModifiers::META
        | KeyModifiers::HYPER;
    if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('c') {
        KeyInput::Quit
    } else if key.modifiers.intersects(chord) {
        KeyInput::Ignore
    } else {
        // Shift passes: capitals, Shift+Tab.
        KeyInput::Key(key.code)
    }
}

pub fn handle_key(app: &mut App, key: KeyCode) {
    // 1. Let current tab handle first
    let shared = app.shared_state();
    let action = match app.current_tab {
        Tab::Home => app.home.handle_key(key, &shared),
        Tab::Config => app.config.handle_key(key, &shared),
        Tab::Logs => app.logs.handle_key(key, &shared),
        Tab::Browser => app.browser.handle_key(key, &shared),
    };

    if let Some(action) = action {
        process_action(app, action);
        return;
    }

    // 2. Common keys (only reached if tab didn't handle)
    if let Some(action) = handle_common_key(key) {
        process_action(app, action);
    }
}

fn handle_mouse(app: &mut App, mouse: MouseEvent) {
    let x = mouse.column;
    let y = mouse.row;

    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => match app.mouse_state.resolve_click(x, y) {
            ClickResult::DoubleClick => dispatch_double_click(app, x, y),
            ClickResult::AreaAction(action) => {
                // While typing in a text field, clicks on shortcut areas must not
                // become characters in the field (Enter/Esc areas still work).
                let typing = app.current_tab == Tab::Config && app.config.text_input_active();
                if !(typing && matches!(action, KeyCode::Char(_))) {
                    handle_key(app, action);
                }
            }
            ClickResult::Ignored => {}
            ClickResult::PassThrough => dispatch_click(app, x, y),
        },
        MouseEventKind::ScrollUp => dispatch_scroll(app, ScrollDirection::Up),
        MouseEventKind::ScrollDown => dispatch_scroll(app, ScrollDirection::Down),
        // A kind handled here must also draw (`redraws`).
        _ => {}
    }
}

fn dispatch_double_click(app: &mut App, x: u16, y: u16) {
    let action = match app.current_tab {
        Tab::Config => app.config.handle_double_click(x, y),
        Tab::Browser => app.browser.handle_double_click(x, y),
        _ => None,
    };
    if let Some(action) = action {
        process_action(app, action);
    }
}

fn dispatch_click(app: &mut App, x: u16, y: u16) {
    let action = match app.current_tab {
        Tab::Config => app.config.handle_mouse_click(x, y),
        Tab::Browser => app.browser.handle_mouse_click(x, y),
        Tab::Logs => app.logs.handle_mouse_click(x, y),
        _ => None,
    };
    if let Some(action) = action {
        process_action(app, action);
    }
}

fn dispatch_scroll(app: &mut App, direction: ScrollDirection) {
    let action = match app.current_tab {
        Tab::Home => None,
        Tab::Config => app.config.handle_scroll(direction),
        Tab::Logs => app.logs.handle_scroll(direction),
        Tab::Browser => app.browser.handle_scroll(direction),
    };
    if let Some(action) = action {
        process_action(app, action);
    }
}

// ─────────────────────────────────────────────────────────────
// Action processing
// ─────────────────────────────────────────────────────────────

fn spawn_watcher_op(app: &mut App, op: PendingWatcherOperation, f: fn() -> Result<(), String>) {
    let (tx, rx) = mpsc::channel();
    terminal::spawn_worker(terminal::WATCHER_OP_THREAD, move || {
        let _ = tx.send(f());
    });
    app.start_async_operation(op, rx);
}

pub fn process_action(app: &mut App, action: Action) {
    match action {
        Action::Consumed => {}
        Action::Quit => app.quit(),
        Action::NextTab => app.next_tab(),
        Action::PreviousTab => app.previous_tab(),
        Action::SelectTab(tab) => app.select_tab(tab),
        Action::ShowToast { message, is_error } => app.show_toast(message, is_error),
        Action::StartWatcher => {
            spawn_watcher_op(
                app,
                PendingWatcherOperation::Starting,
                daemon_controller::try_start_watcher,
            );
        }
        Action::StopWatcher => {
            spawn_watcher_op(
                app,
                PendingWatcherOperation::Stopping,
                daemon_controller::try_stop_watcher,
            );
        }
        Action::RestartWatcher => {
            spawn_watcher_op(
                app,
                PendingWatcherOperation::Restarting,
                daemon_controller::try_restart_watcher,
            );
        }
        Action::ConfigSaved(label) => {
            app.show_toast(format!("{label} saved"), false);
            // The watcher applies config changes by itself. Only a watcher from an
            // older build (no config hash in its heartbeat) needs a restart, and not
            // while a watcher operation runs: a start or restart reads the new config
            // anyway, and a stop must not be undone.
            if app.async_operation.is_none()
                && app.watcher_running
                && daemon_controller::heartbeat_lacks_config_hash()
            {
                spawn_watcher_op(
                    app,
                    PendingWatcherOperation::Restarting,
                    daemon_controller::try_restart_watcher,
                );
            }
        }
        Action::ConversionFinished { message, is_error } => {
            let note = app.work_done(is_error);
            app.show_toast(format!("{message}{note}"), is_error);
        }
        Action::CancelConfigChanges => {
            let label = app.config.view.label();
            match app.config.cancel_current_view() {
                Ok(()) => app.show_toast(format!("{label}: changes cancelled"), false),
                Err(e) => app.show_toast(format!("Cannot cancel: {e}"), true),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clicks(mouse: &mut MouseState, x: u16, y: u16) -> [ClickResult; 2] {
        [mouse.resolve_click(x, y), mouse.resolve_click(x, y)]
    }

    /// Input that `handle_event` leaves alone is not followed by a draw; all else is.
    #[test]
    fn only_input_that_can_change_the_screen_redraws() {
        let mouse = |kind| {
            Event::Mouse(MouseEvent {
                kind,
                column: 3,
                row: 4,
                modifiers: KeyModifiers::NONE,
            })
        };
        let key =
            |code, modifiers, kind| Event::Key(KeyEvent::new_with_kind(code, modifiers, kind));
        let press = KeyEventKind::Press;
        for event in [
            mouse(MouseEventKind::Moved),
            mouse(MouseEventKind::Drag(MouseButton::Left)),
            mouse(MouseEventKind::Up(MouseButton::Left)),
            mouse(MouseEventKind::Down(MouseButton::Right)),
            mouse(MouseEventKind::ScrollLeft),
            key(
                KeyCode::Char('j'),
                KeyModifiers::NONE,
                KeyEventKind::Release,
            ),
            key(KeyCode::Char('d'), KeyModifiers::CONTROL, press),
        ] {
            assert!(!redraws(&event), "{event:?}");
        }
        for event in [
            mouse(MouseEventKind::Down(MouseButton::Left)),
            mouse(MouseEventKind::ScrollUp),
            mouse(MouseEventKind::ScrollDown),
            key(KeyCode::Char('j'), KeyModifiers::NONE, press),
            key(KeyCode::Char('j'), KeyModifiers::NONE, KeyEventKind::Repeat),
            key(KeyCode::Char('J'), KeyModifiers::SHIFT, press),
            key(KeyCode::Char('c'), KeyModifiers::CONTROL, press),
            Event::Resize(80, 24),
            Event::FocusGained,
            Event::Paste("a".to_string()),
        ] {
            assert!(redraws(&event), "{event:?}");
        }
    }

    #[test]
    fn ctrl_c_quits_and_other_chords_are_ignored() {
        let key = |code, modifiers| key_input(KeyEvent::new(code, modifiers));
        assert_eq!(
            key(KeyCode::Char('c'), KeyModifiers::CONTROL),
            KeyInput::Quit
        );
        for (code, modifiers) in [
            (KeyCode::Char('d'), KeyModifiers::CONTROL),
            (KeyCode::Char('u'), KeyModifiers::CONTROL),
            (
                KeyCode::Char('c'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            (KeyCode::Char('q'), KeyModifiers::ALT),
            (KeyCode::Char('s'), KeyModifiers::SUPER),
        ] {
            assert_eq!(
                key(code, modifiers),
                KeyInput::Ignore,
                "{code:?} {modifiers:?}"
            );
        }
        assert_eq!(
            key(KeyCode::Char('c'), KeyModifiers::NONE),
            KeyInput::Key(KeyCode::Char('c'))
        );
        assert_eq!(
            key(KeyCode::Char('A'), KeyModifiers::SHIFT),
            KeyInput::Key(KeyCode::Char('A'))
        );
        assert_eq!(
            key(KeyCode::BackTab, KeyModifiers::SHIFT),
            KeyInput::Key(KeyCode::BackTab)
        );
    }

    #[test]
    fn quick_clicks_on_a_navigation_shortcut_repeat_it() {
        let mut mouse = MouseState::default();
        mouse.add(Rect::new(0, 0, 1, 1), KeyCode::Down);
        assert!(matches!(
            clicks(&mut mouse, 0, 0),
            [
                ClickResult::AreaAction(KeyCode::Down),
                ClickResult::AreaAction(KeyCode::Down)
            ]
        ));
    }

    #[test]
    fn quick_clicks_on_other_shortcuts_act_once() {
        let mut mouse = MouseState::default();
        mouse.add(Rect::new(0, 0, 6, 1), KeyCode::Char('d'));
        mouse.add(Rect::new(10, 0, 4, 1), KeyCode::Char('s'));
        assert!(matches!(
            clicks(&mut mouse, 1, 0),
            [
                ClickResult::AreaAction(KeyCode::Char('d')),
                ClickResult::Ignored
            ]
        ));
        // Another area right after counts as a new click.
        assert!(matches!(
            mouse.resolve_click(11, 0),
            ClickResult::AreaAction(KeyCode::Char('s'))
        ));
    }

    #[test]
    fn a_shortcut_that_moved_after_the_first_click_is_still_the_same() {
        let mut mouse = MouseState::default();
        mouse.add(Rect::new(10, 0, 15, 1), KeyCode::Char('m'));
        let first = mouse.resolve_click(12, 0);
        // Redrawn with a longer label: the area moved left and grew.
        mouse.clear();
        mouse.add(Rect::new(8, 0, 20, 1), KeyCode::Char('m'));
        let second = mouse.resolve_click(12, 0);
        assert!(matches!(
            [first, second],
            [
                ClickResult::AreaAction(KeyCode::Char('m')),
                ClickResult::Ignored
            ]
        ));
    }

    #[test]
    fn steady_clicks_on_a_shortcut_act_again_after_the_window() {
        let mut mouse = MouseState::default();
        mouse.add(Rect::new(0, 0, 6, 1), KeyCode::Char('m'));
        let start = Instant::now();
        let at = |ms| start + std::time::Duration::from_millis(ms);
        // A click every 200 ms: the second falls in the window of the first and is
        // ignored; the third is 400 ms after the first that acted, so it acts.
        let results: Vec<_> = [0, 200, 400, 600]
            .into_iter()
            .map(|ms| mouse.resolve_click_at(1, 0, at(ms)))
            .collect();
        assert!(matches!(
            results.as_slice(),
            [
                ClickResult::AreaAction(_),
                ClickResult::Ignored,
                ClickResult::AreaAction(_),
                ClickResult::Ignored
            ]
        ));
    }

    #[test]
    fn quick_clicks_on_navigate_arrows_repeat() {
        let mut mouse = MouseState::default();
        mouse.add(Rect::new(0, 0, 1, 1), KeyCode::Left);
        mouse.add(Rect::new(3, 0, 1, 1), KeyCode::Right);
        let start = Instant::now();
        let at = |ms| start + std::time::Duration::from_millis(ms);
        for x in [0, 3] {
            for ms in [0, 100] {
                assert!(matches!(
                    mouse.resolve_click_at(x, 0, at(1000 * u64::from(x) + ms)),
                    ClickResult::AreaAction(KeyCode::Left | KeyCode::Right)
                ));
            }
        }
    }

    #[test]
    fn quick_clicks_outside_areas_are_a_double_click() {
        let mut mouse = MouseState::default();
        mouse.add(Rect::new(0, 0, 1, 1), KeyCode::Down);
        assert!(matches!(
            clicks(&mut mouse, 5, 5),
            [ClickResult::PassThrough, ClickResult::DoubleClick]
        ));
    }
}
