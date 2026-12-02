pub mod events;
pub mod render;
pub mod state;

pub use state::BrowserState;

use crossterm::event::KeyCode;
use ratatui::Frame;
use ratatui::layout::Rect;

use crate::tui::app::events::MouseState;
use crate::tui::component::{Action, ScrollDirection, SharedState, TabComponent};
use crate::tui::tabs::Tab;

/// Every event handler adjusts the mode to the new selection right away: events are
/// drawn, and further queued events handled, before the next tick.
impl TabComponent for BrowserState {
    fn render(&mut self, f: &mut Frame, area: Rect, shared: &SharedState, mouse: &mut MouseState) {
        render::render(self, f, area, shared, mouse);
    }

    fn handle_key(&mut self, key: KeyCode, shared: &SharedState) -> Option<Action> {
        let action = events::handle_key(self, key, shared);
        self.auto_adjust_mode();
        action
    }

    fn handle_scroll(&mut self, direction: ScrollDirection) -> Option<Action> {
        let action = events::handle_scroll(self, direction);
        self.auto_adjust_mode();
        action
    }

    fn handle_mouse_click(&mut self, x: u16, y: u16) -> Option<Action> {
        let action = events::handle_mouse_click(self, x, y);
        self.auto_adjust_mode();
        action
    }

    fn handle_double_click(&mut self, x: u16, y: u16) -> Option<Action> {
        let action = events::handle_double_click(self, x, y);
        self.auto_adjust_mode();
        action
    }

    fn tick(&mut self, shared: &SharedState) -> Option<Action> {
        // Whatever the tab: the toast is shown anywhere.
        let finished = self.poll_conversion();
        let active = shared.current_tab == Tab::Browser;
        if active && !self.was_active {
            // Pick up protect patterns saved in the Config tab.
            self.reload_rules();
        } else if active {
            // Or changed in the file meanwhile.
            self.tick_rules();
        }
        if !active {
            // Protect always turns back on when leaving the tab.
            self.protect = true;
        }
        self.was_active = active;
        self.dir_browser.tick(active);
        // Also after the list was read again.
        self.auto_adjust_mode();
        finished.map(|(message, is_error)| Action::ConversionFinished { message, is_error })
    }
}
