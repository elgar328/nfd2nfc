use crossterm::event::KeyCode;
use ratatui::Frame;
use ratatui::layout::Rect;

use crate::tui::app::events::MouseState;
use crate::tui::app::state::PendingWatcherOperation;
use crate::tui::tabs::Tab;

/// Read-only shared state passed to tab components (Copy to avoid borrow conflicts)
#[derive(Debug, Clone, Copy)]
pub struct SharedState {
    pub watcher_running: bool,
    /// Running, but waiting to open a watch folder (macOS may be asking for access).
    pub watcher_waiting: bool,
    /// Running, but without an event stream: nothing is watched (it retries).
    pub watcher_stream_down: bool,
    /// Running, but not responding (its heartbeat stopped).
    pub watcher_not_responding: bool,
    pub pending_operation: Option<PendingWatcherOperation>,
    pub current_tab: Tab,
}

/// Scroll direction for mouse wheel events
pub enum ScrollDirection {
    Up,
    Down,
}

/// Actions that a tab component can return to request App-level operations
pub enum Action {
    Quit,
    NextTab,
    PreviousTab,
    SelectTab(Tab),
    ShowToast {
        message: String,
        is_error: bool,
    },
    StartWatcher,
    StopWatcher,
    RestartWatcher,
    /// Config was saved; carries a label for what was saved.
    ConfigSaved(&'static str),
    /// Discard unsaved changes in the current Config view.
    CancelConfigChanges,
    /// A Browser conversion has finished; carries its toast.
    ConversionFinished {
        message: String,
        is_error: bool,
    },
    Consumed,
}

/// Compute the next selection index (clamped to len-1).
pub fn next_index(current: Option<usize>, len: usize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(match current {
        Some(i) => (i + 1).min(len - 1),
        None => 0,
    })
}

/// Compute the previous selection index (saturating at 0).
pub fn prev_index(current: Option<usize>, len: usize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(match current {
        Some(i) => i.saturating_sub(1),
        None => 0,
    })
}

/// Trait that all tab components must implement
pub trait TabComponent {
    fn render(&mut self, f: &mut Frame, area: Rect, shared: &SharedState, mouse: &mut MouseState);
    fn handle_key(&mut self, key: KeyCode, shared: &SharedState) -> Option<Action>;

    fn handle_scroll(&mut self, _direction: ScrollDirection) -> Option<Action> {
        None
    }

    fn handle_mouse_click(&mut self, _x: u16, _y: u16) -> Option<Action> {
        None
    }

    fn handle_double_click(&mut self, _x: u16, _y: u16) -> Option<Action> {
        None
    }

    fn tick(&mut self, _shared: &SharedState) -> Option<Action> {
        None
    }
}
