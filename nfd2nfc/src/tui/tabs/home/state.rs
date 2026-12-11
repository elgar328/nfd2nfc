use std::sync::mpsc::{self, Receiver, TryRecvError};

use crate::tui::component::Action;
use crate::version::{Update, check_update};

#[derive(Debug)]
pub struct HomeState {
    /// A newer release (never `Update::UpToDate`).
    pub update: Option<Update>,
    /// The watch folder a running watcher is waiting to open, as shown.
    pub waiting: Option<String>,
    /// A running watcher has no event stream (it retries).
    pub stream_down: bool,
    /// A watcher runs but does not respond (its heartbeat stopped).
    pub not_responding: bool,
    version_rx: Option<Receiver<Option<Update>>>,
}

impl HomeState {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(check_update().filter(|u| !u.is_up_to_date()));
        });
        Self {
            update: None,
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
            update: None,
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
        self.update = result;
        let message = match self.update.as_ref()? {
            Update::Available(ver) => format!("nfd2nfc v{ver} available"),
            Update::ComingToHomebrew(ver) => {
                format!("nfd2nfc v{ver} released. Homebrew update in progress")
            }
            Update::UpToDate(_) => return None,
        };
        Some(Action::ShowToast {
            message,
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

    fn toast_for(update: Update) -> (Option<String>, Option<Update>) {
        let mut state = HomeState::offline();
        let (tx, rx) = mpsc::channel();
        state.version_rx = Some(rx);
        tx.send(Some(update)).unwrap();
        let message = match state.tick_version_check() {
            Some(Action::ShowToast { message, is_error }) => {
                assert!(!is_error);
                Some(message)
            }
            _ => None,
        };
        (message, state.update)
    }

    #[test]
    fn toasts_a_newer_release() {
        let available = Update::Available("9.0.0".to_string());
        assert_eq!(
            toast_for(available.clone()),
            (
                Some("nfd2nfc v9.0.0 available".to_string()),
                Some(available)
            )
        );
        let coming = Update::ComingToHomebrew("9.0.0".to_string());
        assert_eq!(
            toast_for(coming.clone()),
            (
                Some("nfd2nfc v9.0.0 released. Homebrew update in progress".to_string()),
                Some(coming)
            )
        );
    }
}
