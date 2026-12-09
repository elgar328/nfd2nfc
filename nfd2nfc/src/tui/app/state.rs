use std::sync::mpsc::{Receiver, TryRecvError};

use nfd2nfc_core::config::load_config;
use nfd2nfc_core::constants::HEARTBEAT_CHECK_INTERVAL;

use crate::daemon_controller::{self, WatcherState, WatcherStatus};
use crate::tui::app::events::MouseState;
use crate::tui::app::events::process_action;
use crate::tui::component::{SharedState, TabComponent};
use crate::tui::tabs::{BrowserState, ConfigState, HomeState, LogsState, Tab};
use crate::tui::terminal;
use crate::tui::tick_timer::TickTimer;
use crate::tui::toast::{ToastLevel, ToastState};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingWatcherOperation {
    Starting,
    Stopping,
    Restarting,
}

impl PendingWatcherOperation {
    fn success_state(&self) -> bool {
        matches!(self, Self::Starting | Self::Restarting)
    }

    fn past_tense(&self) -> &'static str {
        match self {
            Self::Starting => "started",
            Self::Stopping => "stopped",
            Self::Restarting => "restarted",
        }
    }

    fn verb(&self) -> &'static str {
        match self {
            Self::Starting => "start",
            Self::Stopping => "stop",
            Self::Restarting => "restart",
        }
    }

    pub fn progress_str(&self) -> &'static str {
        match self {
            Self::Starting => "Starting...",
            Self::Stopping => "Stopping...",
            Self::Restarting => "Restarting...",
        }
    }
}

pub struct AsyncOperation {
    pub kind: PendingWatcherOperation,
    pub result_rx: Receiver<Result<(), String>>,
}

/// Main application state
pub struct App {
    pub running: bool,
    pub force_redraw: bool,
    pub current_tab: Tab,
    pub watcher_running: bool,
    pub home: HomeState,
    pub config: ConfigState,
    pub logs: LogsState,
    pub browser: BrowserState,
    pub toast: ToastState,
    pub async_operation: Option<AsyncOperation>,
    /// Quit was asked for while work ran (a watcher operation or a Browser
    /// conversion): quit once all of it has succeeded.
    quit_pending: bool,
    pub mouse_state: MouseState,
    heartbeat_timer: TickTimer,
}

impl App {
    /// `startup_notes` are shown as toasts: (message, is_error).
    pub fn new(startup_notes: Vec<(String, bool)>) -> Self {
        let watcher = daemon_controller::watcher_state();
        let watcher_running = watcher.running();
        let (loaded_config, load_err) = load_config();
        let mut config = ConfigState::from_config(loaded_config);
        let mut toast = ToastState::new();
        for (message, is_error) in startup_notes {
            let level = if is_error {
                ToastLevel::Error
            } else {
                ToastLevel::Success
            };
            toast.push(message, level);
        }
        if let Some(e) = load_err {
            config.mark_load_error();
            toast.push(e.user_message().to_string(), ToastLevel::Error);
        }

        let mut home = HomeState::new();
        show_watcher_state(&mut home, Some(&watcher));
        Self {
            running: true,
            force_redraw: false,
            current_tab: Tab::Home,
            watcher_running,
            home,
            config,
            logs: LogsState::new(),
            browser: BrowserState::new(),
            toast,
            async_operation: None,
            quit_pending: false,
            mouse_state: MouseState::default(),
            heartbeat_timer: TickTimer::new(HEARTBEAT_CHECK_INTERVAL),
        }
    }

    pub fn shared_state(&self) -> SharedState {
        SharedState {
            watcher_running: self.watcher_running,
            watcher_waiting: self.home.waiting.is_some(),
            watcher_stream_down: self.home.stream_down,
            watcher_not_responding: self.home.not_responding,
            pending_operation: self.async_operation.as_ref().map(|op| op.kind),
            current_tab: self.current_tab,
        }
    }

    pub fn tick(&mut self) {
        self.toast.tick();

        // Check for async operation completion
        if let Some(op) = &self.async_operation {
            let result = match op.result_rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Err(format!(
                    "the operation ended unexpectedly{}",
                    terminal::worker_panic_note(terminal::WATCHER_OP_THREAD)
                ))),
            };
            if let Some(result) = result {
                let kind = op.kind;
                self.async_operation = None;
                match result {
                    Ok(()) => {
                        self.watcher_running = kind.success_state();
                        let state = daemon_controller::watcher_state();
                        show_watcher_state(&mut self.home, self.watcher_running.then_some(&state));
                        self.show_toast(format!("Watcher {}", kind.past_tense()), false);
                        self.work_done(false);
                    }
                    Err(e) => {
                        let note = self.work_done(true);
                        self.show_toast(format!("Failed to {}: {e}{note}", kind.verb()), true);
                    }
                }
            }
        }

        // Update watcher status only when no operation is pending, throttled to
        // HEARTBEAT_CHECK_INTERVAL
        if self.async_operation.is_none() && self.heartbeat_timer.ready() {
            let state = daemon_controller::watcher_state();
            self.watcher_running = state.running();
            show_watcher_state(&mut self.home, Some(&state));
        }

        // Tick all tab components
        let shared = self.shared_state();
        for action in [
            self.home.tick(&shared),
            self.config.tick(&shared),
            self.logs.tick(&shared),
            self.browser.tick(&shared),
        ]
        .into_iter()
        .flatten()
        {
            process_action(self, action);
        }
    }

    pub fn show_toast(&mut self, message: String, is_error: bool) {
        let level = if is_error {
            ToastLevel::Error
        } else {
            ToastLevel::Success
        };
        self.toast.push(message, level);
    }

    pub fn start_async_operation(
        &mut self,
        operation: PendingWatcherOperation,
        rx: Receiver<Result<(), String>>,
    ) {
        self.async_operation = Some(AsyncOperation {
            kind: operation,
            result_rx: rx,
        });
    }

    /// What a quit waits for, if anything runs: a watcher operation or a Browser
    /// conversion.
    fn busy_text(&self) -> Option<String> {
        if let Some(op) = &self.async_operation {
            return Some(format!("the watcher has {}", op.kind.past_tense()));
        }
        self.browser
            .converting
            .as_ref()
            .map(|_| "the conversion has finished".to_string())
    }

    /// Quit. While a watcher operation or a conversion runs, quit once it has
    /// finished successfully (leaving in the middle would hide whether it did); after
    /// a failure the quit is cancelled (`work_done`). Asking again quits at once.
    pub fn quit(&mut self) {
        match self.busy_text() {
            Some(what) if !self.quit_pending => {
                self.quit_pending = true;
                self.show_toast(
                    format!("Quitting once {what} (q or Ctrl+C again: quit now)"),
                    false,
                );
            }
            _ => self.running = false,
        }
    }

    /// Work that a quit may wait for has ended. After a failure the quit is cancelled
    /// so that the failure is seen (the returned note goes into its message);
    /// otherwise it happens once nothing else runs.
    pub fn work_done(&mut self, failed: bool) -> &'static str {
        if !self.quit_pending {
            return "";
        }
        if failed {
            self.quit_pending = false;
            return " (quit cancelled)";
        }
        if self.busy_text().is_none() {
            self.running = false;
        }
        ""
    }

    pub fn next_tab(&mut self) {
        self.show_tab(self.current_tab.next());
    }

    pub fn previous_tab(&mut self) {
        self.show_tab(self.current_tab.previous());
    }

    pub fn select_tab(&mut self, tab: Tab) {
        self.show_tab(tab);
    }

    /// Show `tab`. What a tab catches up on when shown, or resets when left, is done
    /// here rather than on a tick: keys queued after the switch are handled before
    /// the next tick, and leaving a tab and coming back may fall between two ticks.
    fn show_tab(&mut self, tab: Tab) {
        self.current_tab = tab;
        self.force_redraw = true;
        if tab == Tab::Browser {
            self.browser.shown();
        } else {
            self.browser.hidden();
        }
        if tab == Tab::Config {
            self.config.shown();
        }
    }
}

/// What a running watcher reports besides running (`None`: none runs): that it does not
/// respond, else the watch folder it is waiting to open (as shown on the Home tab) or
/// that it has no event stream.
fn show_watcher_state(home: &mut HomeState, state: Option<&WatcherState>) {
    home.not_responding = state.is_some_and(|s| s.status == WatcherStatus::NotResponding);
    // The state line of a watcher that does not respond is not current.
    let info = state
        .and_then(|s| s.info.as_ref())
        .filter(|_| !home.not_responding);
    home.waiting = info
        .and_then(|i| i.waiting.as_ref())
        .map(daemon_controller::wait_target);
    home.stream_down = info.is_some_and(|i| i.stream_down);
}
