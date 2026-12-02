use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use crate::log_service::{self, LogEntry, LogStream};
use crate::tui::text_util;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};

// ─────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────

const BOTTOM_PADDING_LINES: usize = 1;
pub(super) const MAX_LOG_ENTRIES: usize = 100_000;

// ─────────────────────────────────────────────────────────────
// LineCache
// ─────────────────────────────────────────────────────────────

/// A single cached wrapped line ready for rendering
pub struct CachedLine {
    pub text: String,
    pub style: Style,
    pub is_first: bool,
    pub display_time: String,
    pub entry_index: usize, // absolute index (monotonically increasing)
}

pub struct LineCache {
    pub lines: VecDeque<CachedLine>,
    width: usize,
    dirty: bool,
}

impl LineCache {
    pub fn new() -> Self {
        Self {
            lines: VecDeque::new(),
            width: 0,
            dirty: true,
        }
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    pub fn needs_rebuild(&self, width: usize) -> bool {
        self.dirty || self.width != width
    }

    /// Full rebuild from all entries. Used on width change or initial load.
    pub fn rebuild(
        &mut self,
        entries: &VecDeque<LogEntry>,
        available_width: usize,
        base_index: usize,
    ) {
        self.lines.clear();

        for (i, entry) in entries.iter().enumerate() {
            let abs_index = base_index + i;
            let msg_style = entry_style(entry);

            let wrapped = text_util::wrap_text(&entry.message, available_width);
            self.push_wrapped_lines(wrapped, msg_style, &entry.display_time, abs_index);
        }

        self.push_padding(base_index + entries.len());

        self.width = available_width;
        self.dirty = false;
    }

    /// Append lines for a single new entry (incremental update).
    /// Returns the number of lines added (excluding padding replacement).
    pub fn append_entry(
        &mut self,
        entry: &LogEntry,
        abs_index: usize,
        available_width: usize,
    ) -> usize {
        // Remove old bottom padding
        self.remove_padding();

        let msg_style = entry_style(entry);
        let wrapped = text_util::wrap_text(&entry.message, available_width);
        let line_count = wrapped.len();

        self.push_wrapped_lines(wrapped, msg_style, &entry.display_time, abs_index);

        // Re-add bottom padding
        self.push_padding(abs_index + 1);

        line_count
    }

    /// Remove cached lines belonging to the oldest entry (smallest entry_index).
    /// Returns the number of lines removed.
    pub fn remove_oldest_entry(&mut self) -> usize {
        if self.lines.is_empty() {
            return 0;
        }

        let oldest_index = self.lines[0].entry_index;
        let count = self
            .lines
            .iter()
            .take_while(|l| l.entry_index == oldest_index)
            .count();

        // From the front of a VecDeque: the other lines are not moved.
        self.lines.drain(..count);
        count
    }

    /// Returns the line index of the first line belonging to the given entry_index
    pub fn first_line_of_entry(&self, entry_index: usize) -> usize {
        self.lines
            .iter()
            .position(|line| line.entry_index == entry_index && line.is_first)
            .unwrap_or(0)
    }

    pub fn total_lines(&self) -> usize {
        self.lines.len()
    }

    fn push_wrapped_lines(
        &mut self,
        wrapped: Vec<String>,
        style: Style,
        display_time: &str,
        entry_index: usize,
    ) {
        for (j, text) in wrapped.into_iter().enumerate() {
            self.lines.push_back(CachedLine {
                text,
                style,
                is_first: j == 0,
                display_time: if j == 0 {
                    display_time.to_string()
                } else {
                    String::new()
                },
                entry_index,
            });
        }
    }

    fn remove_padding(&mut self) {
        // The padding lines are always last (pushed after every rebuild and append),
        // and an entry may end with empty lines of its own.
        for _ in 0..BOTTOM_PADDING_LINES {
            self.lines.pop_back();
        }
    }

    fn push_padding(&mut self, padding_index: usize) {
        for _ in 0..BOTTOM_PADDING_LINES {
            self.lines.push_back(CachedLine {
                text: String::new(),
                style: Style::default(),
                is_first: false,
                display_time: String::new(),
                entry_index: padding_index,
            });
        }
    }
}

fn entry_style(entry: &LogEntry) -> Style {
    match entry.level.as_str() {
        "Fault" => Style::default().fg(Color::Red),
        "Error" => Style::default().fg(Color::Yellow),
        "Debug" | "Info" => Style::default().fg(Color::DarkGray),
        _ => Style::default(),
    }
}

// ─────────────────────────────────────────────────────────────
// LogsState
// ─────────────────────────────────────────────────────────────

/// What the reading threads send to the UI thread.
enum LogEvent {
    Live(LogEntry),
    History(Result<Vec<LogEntry>, String>),
}

pub struct LogsState {
    pub entries: VecDeque<LogEntry>,
    /// The first line shown while not following the end (see `top_line`).
    pub scroll_offset: usize,
    /// Follow the end: new lines scroll into view.
    pub auto_scroll: bool,
    pub line_cache: LineCache,

    pub is_initial_loading: bool,
    /// Why past logs could not be read.
    pub history_error: Option<String>,
    /// Why new logs are not followed.
    pub stream_error: Option<String>,
    pub visible_height: usize,
    /// Where the log lines were drawn in the last render, for mouse hit tests.
    pub log_rows: Rect,

    /// Monotonically increasing counter for absolute entry indexing.
    /// The entry at entries[0] has absolute index = next_entry_index - entries.len().
    next_entry_index: usize,

    event_receiver: Receiver<LogEvent>,
    /// Kept so that the `log` process ends with the TUI.
    _log_stream: Option<LogStream>,
}

impl std::fmt::Debug for LogsState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogsState")
            .field("entries_len", &self.entries.len())
            .field("scroll_offset", &self.scroll_offset)
            .field("auto_scroll", &self.auto_scroll)
            .field("is_initial_loading", &self.is_initial_loading)
            .finish()
    }
}

impl LogsState {
    pub fn new() -> Self {
        let (event_tx, event_rx) = mpsc::channel();

        // Initial load thread
        let load_tx = event_tx.clone();
        std::thread::spawn(move || {
            let _ = load_tx.send(LogEvent::History(load_all_logs()));
        });

        // Streaming thread: it ends when the stream is dropped with this state.
        let (log_stream, stream_error) = match LogStream::start(Stdio::null()) {
            Ok((stream, entries)) => {
                let stream_tx = event_tx;
                std::thread::spawn(move || {
                    for entry in entries {
                        if stream_tx.send(LogEvent::Live(entry)).is_err() {
                            break;
                        }
                    }
                });
                (Some(stream), None)
            }
            Err(e) => (None, Some(e)),
        };

        Self {
            entries: VecDeque::new(),
            scroll_offset: 0,
            auto_scroll: true,
            line_cache: LineCache::new(),
            is_initial_loading: true,
            history_error: None,
            stream_error,
            visible_height: 0,
            log_rows: Rect::default(),
            next_entry_index: 0,
            event_receiver: event_rx,
            _log_stream: log_stream,
        }
    }

    /// With these entries as the loaded history, and no `log` process.
    #[cfg(test)]
    pub fn with_history(entries: Vec<LogEntry>) -> Self {
        Self::with_history_result(Ok(entries))
    }

    /// With this result of reading past logs, and no `log` process.
    #[cfg(test)]
    pub fn with_history_result(history: Result<Vec<LogEntry>, String>) -> Self {
        let (mut state, send) = Self::loading();
        send(history);
        state.process_events();
        state
    }

    /// Still loading, with no `log` process; the returned function sends the result
    /// of reading past logs (picked up by `process_events`).
    #[cfg(test)]
    pub fn loading() -> (Self, impl FnOnce(Result<Vec<LogEntry>, String>)) {
        let (event_tx, event_rx) = mpsc::channel();
        let state = Self {
            entries: VecDeque::new(),
            scroll_offset: 0,
            auto_scroll: true,
            line_cache: LineCache::new(),
            is_initial_loading: true,
            history_error: None,
            stream_error: None,
            visible_height: 0,
            log_rows: Rect::default(),
            next_entry_index: 0,
            event_receiver: event_rx,
            _log_stream: None,
        };
        let send = move |history| {
            let _ = event_tx.send(LogEvent::History(history));
        };
        (state, send)
    }

    /// The absolute index of the first entry currently in the deque.
    pub fn base_index(&self) -> usize {
        self.next_entry_index - self.entries.len()
    }

    pub fn process_events(&mut self) {
        loop {
            match self.event_receiver.try_recv() {
                Ok(LogEvent::Live(entry)) => {
                    let abs_index = self.next_entry_index;
                    self.entries.push_back(entry);
                    self.next_entry_index += 1;

                    // Incremental cache update (only if cache is clean and width is known)
                    if !self.line_cache.dirty && self.line_cache.width > 0 {
                        self.line_cache.append_entry(
                            self.entries.back().unwrap(),
                            abs_index,
                            self.line_cache.width,
                        );
                    } else {
                        self.line_cache.mark_dirty();
                    }

                    // Evict oldest entries if over capacity
                    self.evict_overflow();
                }
                Ok(LogEvent::History(Ok(entries))) => {
                    self.merge_initial(entries);
                    self.is_initial_loading = false;
                }
                Ok(LogEvent::History(Err(e))) => {
                    self.history_error = Some(e);
                    self.is_initial_loading = false;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
    }

    fn merge_initial(&mut self, historical: Vec<LogEntry>) {
        let cutoff = historical.last().map(|e| &e.full_timestamp);
        let live_entries: Vec<LogEntry> = self
            .entries
            .drain(..)
            .filter(|e| cutoff.is_none_or(|ts| e.full_timestamp > *ts))
            .collect();

        self.entries = VecDeque::from(historical);
        self.entries.extend(live_entries);

        // Truncate to MAX_LOG_ENTRIES from the front if needed
        if self.entries.len() > MAX_LOG_ENTRIES {
            let excess = self.entries.len() - MAX_LOG_ENTRIES;
            self.entries.drain(..excess);
        }

        self.next_entry_index = self.entries.len();
        // Following the end (or not) stays as it is.
        self.line_cache.mark_dirty();
    }

    /// Evict oldest entries when over MAX_LOG_ENTRIES.
    /// Adjusts scroll_offset and line cache incrementally.
    fn evict_overflow(&mut self) {
        while self.entries.len() > MAX_LOG_ENTRIES {
            self.entries.pop_front();

            // Remove corresponding lines from cache
            if !self.line_cache.dirty {
                let removed_lines = self.line_cache.remove_oldest_entry();

                // Adjust scroll offset
                if !self.auto_scroll {
                    if self.scroll_offset < removed_lines {
                        self.scroll_offset = 0;
                    } else {
                        self.scroll_offset -= removed_lines;
                    }
                }
            }
        }
    }

    pub fn go_to_top(&mut self) {
        self.scroll_offset = 0;
        self.auto_scroll = false;
    }

    pub fn go_to_bottom(&mut self) {
        self.auto_scroll = true;
    }

    /// The largest first line: the end of the logs at the bottom.
    pub fn max_offset(&self) -> usize {
        self.line_cache
            .total_lines()
            .saturating_sub(self.visible_height)
    }

    /// The first line shown.
    pub fn top_line(&self) -> usize {
        if self.auto_scroll {
            self.max_offset()
        } else {
            self.scroll_offset.min(self.max_offset())
        }
    }

    pub fn scroll_up(&mut self, amount: usize) {
        self.scroll_offset = self.top_line().saturating_sub(amount);
        self.auto_scroll = false;
    }

    pub fn scroll_down(&mut self, amount: usize) {
        let max = self.max_offset();
        self.scroll_offset = self.top_line().saturating_add(amount).min(max);
        if self.scroll_offset >= max {
            self.auto_scroll = true;
        }
    }

    pub fn is_loading(&self) -> bool {
        self.is_initial_loading
    }
}

// ─────────────────────────────────────────────────────────────
// Log loading
// ─────────────────────────────────────────────────────────────

fn load_all_logs() -> Result<Vec<LogEntry>, String> {
    log_service::get_log_history("365d")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(message: &str) -> LogEntry {
        LogEntry {
            display_time: "12-02 10:00:00".to_string(),
            full_timestamp: "2026-12-02 10:00:00.000000+0900".to_string(),
            message: message.to_string(),
            level: "Default".to_string(),
        }
    }

    #[test]
    fn evicting_an_entry_removes_all_its_lines() {
        let entries: VecDeque<LogEntry> = ["abcdefgh", "ab", "cd"].into_iter().map(entry).collect();
        let mut cache = LineCache::new();
        cache.rebuild(&entries, 5, 0);
        // "abcde", "fgh", "ab", "cd" and the padding.
        assert_eq!(cache.total_lines(), 4 + BOTTOM_PADDING_LINES);
        assert_eq!(cache.remove_oldest_entry(), 2);
        assert_eq!(cache.lines.front().map(|l| l.text.as_str()), Some("ab"));
        cache.append_entry(&entry("ef"), 3, 5);
        let texts: Vec<&str> = cache.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts[..3], ["ab", "cd", "ef"]);
        assert_eq!(cache.total_lines(), 3 + BOTTOM_PADDING_LINES);
    }

    #[test]
    fn a_message_with_line_breaks_keeps_its_empty_lines() {
        let entries: VecDeque<LogEntry> = ["a\n\nb"].into_iter().map(entry).collect();
        let mut cache = LineCache::new();
        cache.rebuild(&entries, 10, 0);
        cache.append_entry(&entry("c"), 1, 10);
        let texts: Vec<&str> = cache.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts[..4], ["a", "", "b", "c"]);
    }
}
