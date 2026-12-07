//! Terminal setup for the TUI, and its restore on exit, on an early error and on a
//! panic.

use std::any::Any;
use std::io::{self, Stdout, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::cursor::Show;
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::{Backend, ClearType, CrosstermBackend, WindowSize};
use ratatui::buffer::Cell;
use ratatui::layout::{Position, Size};

use crate::tui::text_util;

/// The TUI's terminal.
pub type Tui = Terminal<SoundMarkBackend<Stdout>>;

/// `CrosstermBackend` that first clears the columns of a cell holding a halfwidth
/// sound mark (a letter with its marks, joined by `text_util::compose_cells`, laid
/// out in one column more per mark). Terminals differ in the width they give such
/// a pair; one drawing it narrower would otherwise leave what was there before in
/// the columns it does not cover. Clearing first, then printing the pair, leaves
/// the pair whole where it is drawn wider. The cell after it is placed by its own
/// cursor move (the mark's own cell is skipped), so it is never shifted.
pub struct SoundMarkBackend<W: Write>(CrosstermBackend<W>);

impl<W: Write> SoundMarkBackend<W> {
    pub fn new(writer: W) -> Self {
        Self(CrosstermBackend::new(writer))
    }
}

impl<W: Write> Backend for SoundMarkBackend<W> {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let content: Vec<(u16, u16, &Cell)> = content.collect();
        let marked = |cell: &Cell| text_util::has_sound_mark(cell.symbol());
        if !content.iter().any(|(_, _, cell)| marked(cell)) {
            return self.0.draw(content.into_iter());
        }
        // A space in the cell's style for each column it was laid out in.
        let blanks: Vec<Cell> = content
            .iter()
            .filter(|(_, _, cell)| marked(cell))
            .map(|(_, _, cell)| {
                let mut blank = (*cell).clone();
                blank.set_symbol(" ");
                blank
            })
            .collect();
        let mut blanks = blanks.iter();
        let mut cells = Vec::with_capacity(content.len() + 2 * blanks.len());
        for (x, y, cell) in content {
            if marked(cell)
                && let Some(blank) = blanks.next()
            {
                let columns = text_util::layout_width(cell.symbol());
                for i in 0..u16::try_from(columns).unwrap_or(u16::MAX) {
                    cells.push((x.saturating_add(i), y, blank));
                }
            }
            cells.push((x, y, cell));
        }
        self.0.draw(cells.into_iter())
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        self.0.append_lines(n)
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.0.hide_cursor()
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.0.show_cursor()
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        self.0.get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        self.0.set_cursor_position(position)
    }

    fn clear(&mut self) -> io::Result<()> {
        self.0.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.0.clear_region(clear_type)
    }

    fn size(&self) -> io::Result<Size> {
        self.0.size()
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        self.0.window_size()
    }

    fn flush(&mut self) -> io::Result<()> {
        Backend::flush(&mut self.0)
    }
}

/// Whether the terminal is in its normal state (nothing to restore).
static RESTORED: AtomicBool = AtomicBool::new(true);

/// Worker threads whose panic message is kept for the failure of their work.
pub const WATCHER_OP_THREAD: &str = "watcher-op";
pub const CONVERSION_THREAD: &str = "conversion";

/// The message of the last panic on each kind of worker thread, by thread name: a
/// watcher operation and a conversion may run at the same time.
static WORKER_PANICS: Mutex<Vec<(&'static str, String)>> = Mutex::new(Vec::new());

/// Held by tests that start workers, as they share the panic slots.
#[cfg(test)]
pub static WORKER_TEST_LOCK: Mutex<()> = Mutex::new(());

fn worker_panics() -> std::sync::MutexGuard<'static, Vec<(&'static str, String)>> {
    WORKER_PANICS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Restores the terminal when dropped: on exit and on an early error return.
pub struct TerminalGuard(());

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore();
    }
}

/// Set up the terminal: raw mode, the alternate screen and mouse capture. The panic
/// hook is installed first, so a panic at any point after this restores it all.
pub fn setup() -> io::Result<(Tui, TerminalGuard)> {
    install_panic_hook();
    RESTORED.store(false, Ordering::SeqCst);
    // Before the first step, so that a failure midway is undone too.
    let guard = TerminalGuard(());
    enable_raw_mode()?;
    execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture)?;
    let terminal = Terminal::new(SoundMarkBackend::new(io::stdout()))?;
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
/// panic on another thread leaves the screen alone (printing would draw over it); on
/// a worker thread (`spawn_worker`) its message is kept for the failure the work
/// then reports.
fn install_panic_hook() {
    let ui = std::thread::current().id();
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        if thread.id() == ui {
            restore();
            default(info);
            return;
        }
        record_worker_panic(thread.name(), info.payload());
    }));
}

/// Keep the message of a panic on a worker thread. Other threads (update check, log
/// reading, rayon's) have nobody to report to; a panic in a conversion's rayon task
/// reaches its conversion thread too.
fn record_worker_panic(thread: Option<&str>, payload: &(dyn Any + Send)) {
    let worker = [WATCHER_OP_THREAD, CONVERSION_THREAD]
        .into_iter()
        .find(|name| thread == Some(*name));
    if let Some(name) = worker {
        let message = panic_message(payload);
        let mut panics = worker_panics();
        panics.retain(|(n, _)| *n != name);
        panics.push((name, message));
    }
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

/// Run `work` on a new worker thread named `name`, forgetting an earlier panic of
/// that worker. If the thread cannot be started, `work` is dropped: its result
/// channel then reports that it ended.
pub fn spawn_worker(name: &'static str, work: impl FnOnce() + Send + 'static) {
    worker_panics().retain(|(n, _)| *n != name);
    let _ = std::thread::Builder::new()
        .name(name.to_string())
        .spawn(work);
}

/// " (message)" for a panic of the worker `name` since it started, or "".
pub fn worker_panic_note(name: &str) -> String {
    let mut panics = worker_panics();
    match panics.iter().position(|(n, _)| *n == name) {
        Some(i) => format!(" ({})", panics.remove(i).1),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sound_mark_cells_are_cleared_then_printed_whole() {
        let cell = |symbol: &str| {
            let mut cell = Cell::default();
            cell.set_symbol(symbol);
            cell
        };
        // "ﾃﾞ" joined in column 1 (its mark's column 2 skipped), "ｽ" in column 3.
        let (te, su) = (cell("\u{FF83}\u{FF9E}"), cell("\u{FF7D}"));
        let mut out = Vec::new();
        SoundMarkBackend::new(&mut out)
            .draw([(1, 0, &te), (3, 0, &su)].into_iter())
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.contains("\x1b[1;2H  \x1b[1;2H\u{FF83}\u{FF9E}\x1b[1;4H\u{FF7D}"),
            "{out:?}"
        );

        // Other cells are drawn as by `CrosstermBackend`.
        let (a, b) = (cell("a"), cell("b"));
        let mut plain = Vec::new();
        SoundMarkBackend::new(&mut plain)
            .draw([(1, 0, &a), (2, 0, &b)].into_iter())
            .unwrap();
        let mut direct = Vec::new();
        CrosstermBackend::new(&mut direct)
            .draw([(1, 0, &a), (2, 0, &b)].into_iter())
            .unwrap();
        assert_eq!(plain, direct);
    }

    #[test]
    fn panic_message_reads_str_and_string_payloads() {
        let s: Box<dyn Any + Send> = Box::new("boom");
        assert_eq!(panic_message(s.as_ref()), "boom");
        let s: Box<dyn Any + Send> = Box::new(String::from("index out of bounds"));
        assert_eq!(panic_message(s.as_ref()), "index out of bounds");
        let s: Box<dyn Any + Send> = Box::new(42);
        assert_eq!(panic_message(s.as_ref()), "unknown panic");
    }

    #[test]
    fn worker_panics_are_kept_per_worker() {
        let _lock = WORKER_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Worker threads carry their name.
        let (tx, rx) = std::sync::mpsc::channel();
        spawn_worker(CONVERSION_THREAD, move || {
            let _ = tx.send(std::thread::current().name().map(str::to_string));
        });
        assert_eq!(rx.recv().unwrap().as_deref(), Some(CONVERSION_THREAD));

        let payload = |s: &'static str| -> Box<dyn Any + Send> { Box::new(s) };
        record_worker_panic(Some(WATCHER_OP_THREAD), payload("op failed").as_ref());
        record_worker_panic(
            Some(CONVERSION_THREAD),
            payload("conversion failed").as_ref(),
        );
        // Other threads are not kept.
        record_worker_panic(Some("rayon"), payload("other").as_ref());
        record_worker_panic(None, payload("unnamed").as_ref());

        // Each worker takes only its own message, once.
        assert_eq!(worker_panic_note(CONVERSION_THREAD), " (conversion failed)");
        assert_eq!(worker_panic_note(CONVERSION_THREAD), "");
        assert_eq!(worker_panic_note(WATCHER_OP_THREAD), " (op failed)");
        assert!(worker_panics().is_empty());

        // A new start forgets an earlier panic of that worker.
        record_worker_panic(Some(WATCHER_OP_THREAD), payload("old").as_ref());
        spawn_worker(WATCHER_OP_THREAD, || {});
        assert_eq!(worker_panic_note(WATCHER_OP_THREAD), "");
    }
}
