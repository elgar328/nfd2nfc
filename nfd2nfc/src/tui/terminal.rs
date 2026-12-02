//! Terminal setup for the TUI, and its restore on exit, on an early error and on a
//! panic.

use std::any::Any;
use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::cursor::Show;
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::CrosstermBackend;
use ratatui::{DefaultTerminal, Terminal};

/// Whether the terminal is in its normal state (nothing to restore).
static RESTORED: AtomicBool = AtomicBool::new(true);

/// The message of the last panic on a worker thread, for the failure message of the
/// work it belonged to.
static WORKER_PANIC: Mutex<Option<String>> = Mutex::new(None);

/// Restores the terminal when dropped: on exit and on an early error return.
pub struct TerminalGuard(());

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore();
    }
}

/// Set up the terminal: raw mode, the alternate screen and mouse capture. The panic
/// hook is installed first, so a panic at any point after this restores it all.
pub fn setup() -> io::Result<(DefaultTerminal, TerminalGuard)> {
    install_panic_hook();
    RESTORED.store(false, Ordering::SeqCst);
    // Before the first step, so that a failure midway is undone too.
    let guard = TerminalGuard(());
    enable_raw_mode()?;
    execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture)?;
    let terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    Ok((terminal, guard))
}

/// Put the terminal back as it was (once; later calls do nothing).
fn restore() {
    if RESTORED.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = disable_raw_mode();
    let _ = execute!(
        io::stdout(),
        DisableMouseCapture,
        LeaveAlternateScreen,
        Show
    );
}

/// A panic on the UI thread restores the terminal before the message is printed. A
/// panic on a worker thread leaves the screen alone (printing would draw over it):
/// its message is kept for the failure the work then reports.
fn install_panic_hook() {
    let ui = std::thread::current().id();
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() == ui {
            restore();
            default(info);
        } else {
            let message = panic_message(info.payload());
            *WORKER_PANIC.lock().unwrap_or_else(|e| e.into_inner()) = Some(message);
        }
    }));
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// Forget an earlier worker panic: called when new work starts.
pub fn clear_worker_panic() {
    WORKER_PANIC
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
}

/// " (message)" for a worker panic since the work started, or "".
pub fn worker_panic_note() -> String {
    WORKER_PANIC
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .map(|m| format!(" ({m})"))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panic_message_reads_str_and_string_payloads() {
        let s: Box<dyn Any + Send> = Box::new("boom");
        assert_eq!(panic_message(s.as_ref()), "boom");
        let s: Box<dyn Any + Send> = Box::new(String::from("index out of bounds"));
        assert_eq!(panic_message(s.as_ref()), "index out of bounds");
        let s: Box<dyn Any + Send> = Box::new(42);
        assert_eq!(panic_message(s.as_ref()), "unknown panic");
    }
}
