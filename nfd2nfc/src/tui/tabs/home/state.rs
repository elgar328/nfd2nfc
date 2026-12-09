use std::sync::mpsc::{self, Receiver, TryRecvError};

use crate::tui::component::Action;
use crate::version::{is_newer_than_current, latest_release};

#[derive(Debug)]
pub struct HomeState {
    pub available_update: Option<String>,
    /// The watch folder a running watcher is waiting to open, as shown.
    pub waiting: Option<String>,
    /// A running watcher has no event stream (it retries).
    pub stream_down: bool,
    /// A watcher runs but does not respond (its heartbeat stopped).
    pub not_responding: bool,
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
            not_responding: false,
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
            not_responding: false,
            version_rx: None,
        }
    }

    pub fn tick_version_check(&mut self) -> Option<Action> {
        let result = match self.version_rx.as_ref()?.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            // The check ended without a result: stop asking.
            Err(TryRecvError::Disconnected) => None,
        };
        self.version_rx = None;
        self.available_update = result;
        let ver = self.available_update.as_deref()?;
        Some(Action::ShowToast {
            message: format!("nfd2nfc v{ver} available"),
            is_error: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_that_ended_without_a_result_is_dropped() {
        let mut state = HomeState::offline();
        let (tx, rx) = mpsc::channel();
        state.version_rx = Some(rx);
        assert!(state.tick_version_check().is_none());
        assert!(state.version_rx.is_some(), "still running");
        drop(tx);
        assert!(state.tick_version_check().is_none());
        assert!(state.version_rx.is_none());
    }
}
