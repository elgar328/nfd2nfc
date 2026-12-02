use std::sync::mpsc::{self, Receiver};

use crate::tui::component::Action;
use crate::version::{is_newer_than_current, latest_release};

#[derive(Debug)]
pub struct HomeState {
    pub available_update: Option<String>,
    /// The watch folder a running watcher is waiting to open, as shown.
    pub waiting: Option<String>,
    /// A running watcher has no event stream (it retries).
    pub stream_down: bool,
    version_rx: Option<Receiver<Option<String>>>,
}

impl HomeState {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(latest_release().filter(|v| is_newer_than_current(v)));
        });
        Self {
            available_update: None,
            waiting: None,
            stream_down: false,
            version_rx: Some(rx),
        }
    }

    /// Without the update check (no thread, no network).
    #[cfg(test)]
    pub fn offline() -> Self {
        Self {
            available_update: None,
            waiting: None,
            stream_down: false,
            version_rx: None,
        }
    }

    pub fn tick_version_check(&mut self) -> Option<Action> {
        if let Some(ref rx) = self.version_rx
            && let Ok(result) = rx.try_recv()
        {
            self.available_update = result;
            self.version_rx = None;
            if let Some(ver) = self.available_update.as_deref() {
                return Some(Action::ShowToast {
                    message: format!("nfd2nfc v{ver} available"),
                    is_error: false,
                });
            }
        }
        None
    }
}
