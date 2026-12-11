use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use crate::log_service::{self, LogEntry, LogStream};
use crate::tui::text_util;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};

// ─────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────

const BOTTOM_PADDING_LINES: usize = 1;
/// Entries kept (past and new). The tab has no search, so more could hardly be read;
/// `nfd2nfc log show` prints all of them.
pub(super) const MAX_LOG_ENTRIES: usize = 10_000;
/// How long after the merge a live entry not newer than the last past entry counts as
/// one of them: only entries already on their way then can be. Later, an older
/// timestamp means the clock or time zone was set back, and the entry is new.
const CUTOFF_WINDOW: Duration = Duration::from_secs(5);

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

/// The result of reading past logs: the entries, or why they could not be read.
type History = Result<Vec<LogEntry>, String>;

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
    /// Why new entries stop arriving: `log stream` could not be started, or it ended.
    pub stream_error: Option<String>,
    pub visible_height: usize,
    /// Where the log lines were drawn in the last render, for mouse hit tests.
    pub log_rows: Rect,

    /// Monotonically increasing counter for absolute entry indexing.
    /// The entry at entries[0] has absolute index = next_entry_index - entries.len().
    next_entry_index: usize,

    /// Reading has started (`start`), on the first tick.
    started: bool,
    /// The result of reading past logs, until it has come. A channel of its own: a
    /// reading thread that ends without a result disconnects it.
    history: Option<Receiver<History>>,
    /// New entries while the stream is read; disconnected once its reading thread ends.
    live: Option<Receiver<LogEntry>>,
    /// Kept so that the `log` process ends with the TUI; asked why the stream ended.
    log_stream: Option<LogStream>,
    /// The timestamp of the last past entry and when they were merged: a live entry
    /// that comes later (the channels are separate) but is not newer is already shown.
    /// Kept until a newer entry comes, for at most `CUTOFF_WINDOW`.
    history_cutoff: Option<(String, Instant)>,
    /// The toast for `stream_error`, until `tick` has handed it on (once).
    stream_notice: Option<String>,
}

impl std::fmt::Debug for LogsState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogsState")
            .field("entries_len", &self.entries.len())
            .field("scroll_offset", &self.scroll_offset)
            .field("auto_scroll", &self.auto_scroll)
            .field("is_initial_loading", &self.is_initial_loading)
            .field("started", &self.started)
            .finish()
    }
}

impl LogsState {
    /// Nothing is read until `start`.
    pub fn new() -> Self {
        Self {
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
            started: false,
            history: None,
            live: None,
            log_stream: None,
            history_cutoff: None,
            stream_notice: None,
        }
    }

    /// The toast for why new entries stopped, once.
    pub fn take_stream_notice(&mut self) -> Option<String> {
        self.stream_notice.take()
    }

    /// Start reading, once (on the first tick): the stream first, so no entry falls between it and the
    /// past logs (`merge_initial` drops what both have), then the past logs on a
    /// thread of its own.
    pub fn start(&mut self) {
        if self.started {
            return;
        }
        self.started = true;

        match LogStream::start(Stdio::null()) {
            Ok((stream, entries)) => self.follow(stream, entries),
            Err(e) => self.stream_failed(format!("New logs not shown: {e}"), e),
        }

        // Initial load thread. If it cannot be started, the sender is dropped with it
        // and the history channel reports that as an error.
        let (history_tx, history_rx) = mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("log-history".into())
            .spawn(move || {
                let _ = history_tx.send(load_all_logs());
            });
        self.history = Some(history_rx);
    }

    /// Read `entries` of `stream` on a thread of its own. It ends when the stream is
    /// dropped with this state, or when `log` closes its output (then the live channel
    /// disconnects). If it cannot be started, the sender is dropped with it and that
    /// counts as the stream's end.
    pub(super) fn follow(
        &mut self,
        stream: LogStream,
        entries: impl Iterator<Item = LogEntry> + Send + 'static,
    ) {
        let (live_tx, live_rx) = mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("log-stream".into())
            .spawn(move || {
                for entry in entries {
                    if live_tx.send(entry).is_err() {
                        break;
                    }
                }
            });
        self.live = Some(live_rx);
        self.log_stream = Some(stream);
    }

    /// New entries stop arriving, for `reason`; `notice` is shown once as a toast.
    fn stream_failed(&mut self, notice: String, reason: String) {
        self.stream_notice = Some(notice);
        self.stream_error = Some(reason);
    }

    /// With these entries as the loaded history, and no `log` process.
    #[cfg(test)]
    pub fn with_history(entries: Vec<LogEntry>) -> Self {
        Self::with_history_result(Ok(entries))
    }

    /// With this result of reading past logs, and no `log` process.
    #[cfg(test)]
    pub fn with_history_result(history: History) -> Self {
        let (mut state, send) = Self::loading();
        send(history);
        state.process_events();
        state
    }

    /// Still loading, with no stream; the returned function sends the result of
    /// reading past logs (picked up by `process_events`). Dropping it unsent is a
    /// reading thread that ended without a result.
    #[cfg(test)]
    pub fn loading() -> (Self, impl FnOnce(History)) {
        let (mut state, history_tx, _) = Self::loading_with_live();
        // Its sender is gone: a stream kept here would count as ended.
        state.live = None;
        let send = move |history| {
            let _ = history_tx.send(history);
        };
        (state, send)
    }

    /// Loaded with `entries`, following a stream fed by the returned sender (no `log`
    /// process; dropping the sender ends the stream).
    #[cfg(test)]
    pub fn with_live(entries: Vec<LogEntry>) -> (Self, mpsc::Sender<LogEntry>) {
        let (mut state, history_tx, live_tx) = Self::loading_with_live();
        let _ = history_tx.send(Ok(entries));
        state.process_events();
        (state, live_tx)
    }

    /// Still loading, with a stream: the senders of past logs and of live entries.
    #[cfg(test)]
    pub fn loading_with_live() -> (Self, mpsc::Sender<History>, mpsc::Sender<LogEntry>) {
        let (history_tx, history_rx) = mpsc::channel();
        let (live_tx, live_rx) = mpsc::channel();
        let state = Self {
            started: true,
            history: Some(history_rx),
            live: Some(live_rx),
            ..Self::new()
        };
        (state, history_tx, live_tx)
    }

    /// Move the merge of past logs `by` into the past (for the cutoff window).
    #[cfg(test)]
    pub fn age_history_cutoff(&mut self, by: Duration) {
        if let Some((_, merged_at)) = &mut self.history_cutoff {
            *merged_at = merged_at.checked_sub(by).unwrap();
        }
    }

    /// The absolute index of the first entry currently in the deque.
    pub fn base_index(&self) -> usize {
        self.next_entry_index - self.entries.len()
    }

    pub fn process_events(&mut self) {
        // Live entries first: those that came before the past logs are merged with them.
        self.receive_live();
        self.receive_history();
    }

    fn receive_live(&mut self) {
        // Taken out while entries are pushed (`push_live` borrows all of `self`).
        let Some(live) = self.live.take() else {
            return;
        };
        loop {
            match live.try_recv() {
                Ok(entry) => self.push_live(entry),
                Err(TryRecvError::Empty) => {
                    self.live = Some(live);
                    return;
                }
                Err(TryRecvError::Disconnected) => {
                    // The reading thread ended: `log` closed its output, or reading
                    // failed. New logs stop either way, whatever `log`'s exit status.
                    let reason = self.log_stream.take().map_or_else(
                        || "log stream ended".to_string(),
                        |mut stream| stream.end_reason(),
                    );
                    self.stream_failed(format!("New logs stopped: {reason}"), reason);
                    return;
                }
            }
        }
    }

    fn receive_history(&mut self) {
        let Some(history) = &self.history else {
            return;
        };
        let result = match history.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            // The thread ended (or never started) without a result.
            Err(TryRecvError::Disconnected) => Err("reading them ended unexpectedly".to_string()),
        };
        self.history = None;
        match result {
            Ok(entries) => self.merge_initial(entries),
            Err(e) => self.history_error = Some(e),
        }
        self.is_initial_loading = false;
    }

    fn push_live(&mut self, entry: LogEntry) {
        // Once a newer entry comes or the window has passed, the stream is past the
        // past logs: no later entry can be among them (and a clock set back must not
        // hide new entries).
        if let Some((cutoff, merged_at)) = self.history_cutoff.take()
            && merged_at.elapsed() < CUTOFF_WINDOW
            && entry.full_timestamp <= cutoff
        {
            // Already among the past logs.
            self.history_cutoff = Some((cutoff, merged_at));
            return;
        }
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

    fn merge_initial(&mut self, historical: Vec<LogEntry>) {
        let cutoff = historical.last().map(|e| &e.full_timestamp);
        let live_entries: Vec<LogEntry> = self
            .entries
            .drain(..)
            .filter(|e| cutoff.is_none_or(|ts| e.full_timestamp > *ts))
            .collect();

        // Kept for live entries still on their way, unless one is already newer.
        self.history_cutoff = if live_entries.is_empty() {
            cutoff.map(|ts| (ts.clone(), Instant::now()))
        } else {
            None
        };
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

    /// Show the first line; still following the end when that is shown too.
    pub fn go_to_top(&mut self) {
        self.scroll_offset = 0;
        self.auto_scroll = self.max_offset() == 0;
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
        // Still at the end (all lines fit): keep following it.
        self.auto_scroll = self.scroll_offset >= self.max_offset();
    }

    pub fn scroll_down(&mut self, amount: usize) {
        let max = self.max_offset();
        self.scroll_offset = self.top_line().saturating_add(amount).min(max);
        if self.scroll_offset >= max {
            self.auto_scroll = true;
        }
    }

    /// Whether `start` has run.
    #[cfg(test)]
    pub fn is_started(&self) -> bool {
        self.started
    }

    /// Until past logs are read, also before reading has started.
    pub fn is_loading(&self) -> bool {
        self.is_initial_loading
    }
}

// ─────────────────────────────────────────────────────────────
// Log loading
// ─────────────────────────────────────────────────────────────

/// The newest `MAX_LOG_ENTRIES` of what the OS still keeps (it removes old logs
/// itself), read newest first from the log store, or with `log show` when the store
/// cannot be read (`log_service::newest_log_history`).
fn load_all_logs() -> History {
    log_service::newest_log_history(MAX_LOG_ENTRIES)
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
