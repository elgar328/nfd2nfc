use nfd2nfc_core::constants::NFD2NFC_SERVICE_LABEL;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::ops::ControlFlow;
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Log entry with timestamp and message
#[derive(Clone, Debug)]
pub struct LogEntry {
    pub display_time: String,   // UI display: "01-21 11:23:45"
    pub full_timestamp: String, // Query use: "2026-01-21 11:23:45.123456+0900"
    pub message: String,
    pub level: String, // macOS unified log messageType: "Default", "Info", "Debug", "Error", "Fault"
}

/// The fields used from one log entry in `log`'s JSON output; others are ignored.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawEntry {
    timestamp: String,
    event_message: String,
    message_type: Option<String>,
}

/// The entry on one line of `log --style ndjson` output. Other JSON styles are read
/// too as far as an entry's fields share one line: a line that is not a JSON object
/// is tried again without surrounding whitespace and a trailing `,`, in braces if it
/// has none. `None` for other lines (the closing `{"count":…,"finished":…}`).
fn parse_raw_entry(line: &str) -> Option<RawEntry> {
    if let Ok(raw) = serde_json::from_str(line) {
        return Some(raw);
    }
    let trimmed = line.trim();
    let trimmed = trimmed.strip_suffix(',').unwrap_or(trimmed);
    if trimmed.starts_with('{') {
        serde_json::from_str(trimmed).ok()
    } else {
        serde_json::from_str(&format!("{{{trimmed}}}")).ok()
    }
}

impl LogEntry {
    /// An entry with `log`'s timestamp text ("2026-01-21 11:23:45.123456+0900"), its
    /// message as logged and its message type ("Default", "Error", …).
    pub(crate) fn new(full_timestamp: String, event_message: &str, level: String) -> Self {
        // "2026-01-21 11:23:45.123456+0900" → "01-21 11:23:45"
        let display_time = {
            let parts: Vec<&str> = full_timestamp.split_whitespace().collect();
            if parts.len() >= 2 {
                let date_part = parts[0]; // "2026-01-21"
                let time_part = parts[1].split('.').next().unwrap_or(""); // "11:23:45"
                // Extract MM-DD and HH:MM:SS
                let date_short = date_part.get(5..).unwrap_or(date_part); // "01-21"
                format!("{} {}", date_short, time_part)
            } else {
                full_timestamp.clone()
            }
        };

        // Composed for display (an NFD name shows as decomposed jamo in a terminal),
        // as the conversion composes: neither NFKC, which would also change characters
        // such as `㈜` or `①` in the logged paths, nor plain NFC, which would replace
        // CJK compatibility ideographs.
        let message = nfd2nfc_core::compose(event_message);

        LogEntry {
            display_time,
            full_timestamp,
            message,
            level,
        }
    }
}

/// Extract LogEntry from a JSON log line
pub fn extract_log_entry(line: &str) -> Option<LogEntry> {
    let raw = parse_raw_entry(line)?;
    Some(LogEntry::new(
        raw.timestamp,
        &raw.event_message,
        raw.message_type.unwrap_or_default(),
    ))
}

/// The watcher's past entries of `duration` (`log show --last`: "30m", "365d",
/// "boot", …), handed to `each` as `log` prints them, so its output (hundreds of MB
/// after a burst of conversions) is never held whole. A failed run is an error only
/// when it printed no entries: whatever it did print is kept (shown rather than
/// nothing). `each` returns `Break` to stop: `log` is ended at once.
pub fn read_log_history(
    duration: &str,
    each: impl FnMut(LogEntry) -> ControlFlow<()>,
) -> Result<(), String> {
    read_history(log_show_command(duration), each)
}

/// The newest `keep` entries of `duration` (see `read_log_history`); only those are
/// held while reading. `log` still prints every entry of `duration`, oldest first, so
/// this takes as long as all of them; the TUI uses it only when `newest_log_history`
/// cannot read the store itself.
pub fn recent_log_history(duration: &str, keep: usize) -> Result<Vec<LogEntry>, String> {
    read_recent(log_show_command(duration), keep)
}

/// The newest `keep` entries the OS still keeps, oldest first, as `log show` gives
/// them. Read newest first from the log store (`log_store`), so only these are read
/// (1-2 s for the newest 10,000 of 1.34M, against 36 s for `log show`). When the
/// store cannot be opened, gives nothing or panics, all of them are read with
/// `log show` instead (with no logs at all, that is a second read of about 1.5 s).
pub fn newest_log_history(keep: usize) -> Result<Vec<LogEntry>, String> {
    store_or(
        // objc2 panics when a method declared to return an object returns nil; its
        // autorelease pools are popped on unwinding.
        std::panic::catch_unwind(|| crate::log_store::newest_entries(keep)),
        || recent_log_history("365d", keep),
    )
}

/// The store's entries if it gave any, else `fallback`.
fn store_or(
    store: std::thread::Result<Result<Vec<LogEntry>, String>>,
    fallback: impl FnOnce() -> Result<Vec<LogEntry>, String>,
) -> Result<Vec<LogEntry>, String> {
    match store {
        Ok(Ok(entries)) if !entries.is_empty() => Ok(entries),
        _ => fallback(),
    }
}

/// The watcher's entries: everything it logs goes to its own subsystem, whatever its
/// label or home folder. The label holds only `[a-z0-9.]`, so it needs no escaping.
pub(crate) fn subsystem_predicate() -> String {
    format!("subsystem == \"{}\"", NFD2NFC_SERVICE_LABEL)
}

fn log_show_command(duration: &str) -> Command {
    let predicate = subsystem_predicate();
    let mut command = Command::new("log");
    command.args([
        "show",
        "--predicate",
        &predicate,
        "--last",
        duration,
        "--style",
        "ndjson",
    ]);
    command
}

/// `recent_log_history` with any command (tests run a shell instead of `log`).
pub(crate) fn read_recent(command: Command, keep: usize) -> Result<Vec<LogEntry>, String> {
    let mut kept = VecDeque::new();
    read_history(command, |entry| {
        kept.push_back(entry);
        if kept.len() > keep {
            kept.pop_front();
        }
        ControlFlow::Continue(())
    })?;
    Ok(kept.into())
}

/// Ends `log` when dropped, also when reading stops by a panic: it would otherwise
/// block on its full output pipe, and the stderr reader, which waits for it, with it.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `read_log_history` with any command (tests run a shell instead of `log`).
pub(crate) fn read_history(
    mut command: Command,
    mut each: impl FnMut(LogEntry) -> ControlFlow<()>,
) -> Result<(), String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to execute log show command: {e}"))?;
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let mut child = KillOnDrop(child);
    let (Some(stdout), Some(mut stderr)) = (stdout, stderr) else {
        return Err("Failed to capture log show output".to_string());
    };
    // `child` is moved in, so a panic ends `log` before the scope waits for the
    // stderr reader.
    std::thread::scope(move |s| {
        // Read on a thread of its own: `log` would block on a full stderr pipe while
        // its output is read here.
        let errors = std::thread::Builder::new()
            .name("log-show-stderr".into())
            .spawn_scoped(s, move || {
                let mut text = Vec::new();
                let _ = stderr.read_to_end(&mut text);
                text
            })
            .map_err(|e| format!("Failed to read log show: {e}"))?;

        // Lines as bytes, like `LogStream`: a line that is not UTF-8 is read lossily.
        let mut read = 0usize;
        let mut read_error = None;
        for line in BufReader::new(stdout).split(b'\n') {
            match line {
                Ok(line) => {
                    if let Some(entry) = extract_log_entry(&String::from_utf8_lossy(&line)) {
                        read += 1;
                        if each(entry).is_break() {
                            // `log` would otherwise run on to the end of its output.
                            let _ = child.0.kill();
                            break;
                        }
                    }
                }
                Err(e) => {
                    // `log` would block on the full pipe.
                    let _ = child.0.kill();
                    read_error = Some(e);
                    break;
                }
            }
        }
        let status = child.0.wait();
        let errors = errors.join().unwrap_or_default();

        if read > 0 {
            return Ok(());
        }
        if let Some(e) = read_error {
            return Err(format!("Failed to read log show output: {e}"));
        }
        let status = status.map_err(|e| format!("log show failed ({e})"))?;
        if status.success() {
            return Ok(());
        }
        let err = String::from_utf8_lossy(&errors).trim().to_string();
        Err(if err.is_empty() {
            format!("log show failed ({status})")
        } else {
            err
        })
    })
}

/// A running `log stream` of the watcher's messages. Dropping it ends the `log`
/// process, which would otherwise run on until its next write found no reader.
pub struct LogStream {
    child: Child,
}

/// How long `end_reason` waits for `log` to exit once its output has ended.
const EXIT_WAIT: Duration = Duration::from_millis(500);

impl LogStream {
    /// Start streaming. The entries arrive through the returned iterator, which ends
    /// once the stream is dropped or `log` closes its output (see `end_reason`).
    /// `stderr` is where `log`'s own messages go: `Stdio::null()` in the TUI (they
    /// would garble the screen), inherited by the CLI (its user should see why the
    /// stream ended).
    pub fn start(
        stderr: Stdio,
    ) -> Result<(LogStream, impl Iterator<Item = LogEntry> + Send + 'static), String> {
        let predicate = subsystem_predicate();
        let mut command = Command::new("log");
        command.args(["stream", "--predicate", &predicate, "--style", "ndjson"]);
        Self::spawn(command, stderr)
    }

    /// `start` with any command (tests run a shell instead of `log`).
    pub(crate) fn spawn(
        mut command: Command,
        stderr: Stdio,
    ) -> Result<(LogStream, impl Iterator<Item = LogEntry> + Send + 'static), String> {
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .map_err(|e| format!("Failed to start log stream: {e}"))?;
        let stdout = child.stdout.take();
        let stream = LogStream { child };
        let stdout = stdout.ok_or("Failed to capture log stream output")?;
        // Lines as bytes: a line that is not UTF-8 is read lossily instead of ending
        // the stream.
        let entries = BufReader::new(stdout)
            .split(b'\n')
            .map_while(Result::ok)
            .filter_map(|line| extract_log_entry(&String::from_utf8_lossy(&line)));
        Ok((stream, entries))
    }

    /// Why the stream ended, once its entries have: "log stream ended", with `log`'s
    /// exit status unless it succeeded. A stream ends by itself only when something is
    /// wrong (`log` also exits with 0, e.g. after a SIGINT), so callers take any end as
    /// a failure. Waits at most `EXIT_WAIT` for `log` to exit, then ends it (reading
    /// can stop while it still runs), so this never blocks for long.
    pub fn end_reason(&mut self) -> String {
        let deadline = Instant::now() + EXIT_WAIT;
        let status = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                _ => {
                    let _ = self.child.kill();
                    break self.child.wait();
                }
            }
        };
        match status {
            Ok(status) => match (status.code(), status.signal()) {
                (Some(0), _) => "log stream ended".to_string(),
                (Some(code), _) => format!("log stream ended (exit status {code})"),
                (None, Some(signal)) => format!("log stream ended (killed by signal {signal})"),
                (None, None) => format!("log stream ended ({status})"),
            },
            Err(e) => format!("log stream ended ({e})"),
        }
    }
}

impl Drop for LogStream {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfd2nfc_core::normalizer::NormalizationTarget;
    use std::sync::mpsc;

    const LINE: &str = r#"{"timestamp":"2026-12-02 11:23:45.123456+0900","messageType":"Default","eventMessage":"hello"}"#;

    fn sh(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    /// Past entries printed by `script` run by `sh`, read like `log show`'s. Read on
    /// a thread, so a reader that blocks fails the test instead of hanging it.
    fn shell_history(script: &str) -> Result<Vec<LogEntry>, String> {
        let command = sh(script);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut entries = Vec::new();
            let result = read_history(command, |e| {
                entries.push(e);
                ControlFlow::Continue(())
            });
            let _ = tx.send(result.map(|()| entries));
        });
        rx.recv_timeout(Duration::from_secs(10))
            .expect("reading past logs blocked")
    }

    /// A line of `log show` output with this message.
    fn line(message: &str) -> String {
        format!(r#"{{"timestamp":"2026-12-02 11:23:45.1+0900","eventMessage":"{message}"}}"#)
    }

    #[test]
    fn failed_log_show_is_an_error() {
        let err = shell_history("echo 'log: --last parameter must be <num>[s|m|h|d]' >&2; exit 64")
            .unwrap_err();
        assert_eq!(err, "log: --last parameter must be <num>[s|m|h|d]");
        let err = shell_history("exit 1").unwrap_err();
        assert!(err.starts_with("log show failed"), "{err}");
    }

    #[test]
    fn entries_of_a_failed_run_are_kept() {
        let entries = shell_history(&format!("echo '{LINE}'; echo partial >&2; exit 1")).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].message, "hello");
    }

    #[test]
    fn past_lines_that_are_not_utf8_are_read_lossily() {
        let entries = shell_history(&format!("printf '\\377\\n'; echo '{LINE}'")).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].message, "hello");
    }

    /// `log` writing much to stderr before its entries does not block reading them.
    #[test]
    fn a_full_stderr_pipe_does_not_block() {
        let entries = shell_history(&format!(
            "head -c 200000 /dev/zero | tr '\\0' x >&2; echo '{LINE}'"
        ))
        .unwrap();
        assert_eq!(entries.len(), 1);
    }

    /// A panic while entries are handed over ends `log` at once (it would otherwise
    /// run on, here for 30 s, with the stderr reader waiting for it).
    #[test]
    fn a_panic_while_reading_ends_log() {
        let command = sh(&format!("echo '{LINE}'; exec sleep 30"));
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                read_history(command, |_| panic!("reading stopped"))
            }));
            let _ = tx.send(result.is_err());
        });
        let panicked = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("log was not ended after the panic");
        assert!(panicked);
    }

    /// Stopping ends `log` at once (it would otherwise run on, here for 30 s).
    #[test]
    fn stopping_ends_log() {
        let command = sh(&format!("echo '{LINE}'; echo '{LINE}'; exec sleep 30"));
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut handed = 0;
            let result = read_history(command, |_| {
                handed += 1;
                ControlFlow::Break(())
            });
            let _ = tx.send((result, handed));
        });
        let (result, handed) = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("log was not ended when reading stopped");
        assert_eq!(result, Ok(()));
        assert_eq!(handed, 1);
    }

    #[test]
    fn only_the_newest_entries_are_kept() {
        let script = (1..=5)
            .map(|i| format!("echo '{}'", line(&i.to_string())))
            .collect::<Vec<_>>()
            .join("; ");
        let messages = |keep| -> Vec<String> {
            read_recent(sh(&script), keep)
                .unwrap()
                .into_iter()
                .map(|e| e.message)
                .collect()
        };
        assert_eq!(messages(2), ["4", "5"]);
        assert_eq!(messages(10), ["1", "2", "3", "4", "5"]);
    }

    /// The store's entries are used when it gave any; otherwise `log show`'s.
    #[test]
    fn the_store_is_used_unless_it_gives_nothing() {
        let messages = |result: Result<Vec<LogEntry>, String>| -> Result<Vec<String>, String> {
            result.map(|entries| entries.into_iter().map(|e| e.message).collect())
        };
        let fallback = || Ok(vec![extract_log_entry(&line("shown")).unwrap()]);

        let store = Ok(Ok(vec![extract_log_entry(&line("stored")).unwrap()]));
        let used = store_or(store, || {
            panic!("read again although the store gave entries")
        });
        assert_eq!(messages(used), Ok(vec!["stored".to_string()]));

        assert_eq!(
            messages(store_or(Ok(Ok(Vec::new())), fallback)),
            Ok(vec!["shown".to_string()])
        );
        assert_eq!(
            messages(store_or(Ok(Err("no store".to_string())), fallback)),
            Ok(vec!["shown".to_string()])
        );
        assert_eq!(
            messages(store_or(Err(Box::new("panicked")), fallback)),
            Ok(vec!["shown".to_string()])
        );
        assert_eq!(
            messages(store_or(Ok(Err("no store".to_string())), || {
                Err("log show failed".to_string())
            })),
            Err("log show failed".to_string())
        );
    }

    #[test]
    fn parses_an_ndjson_line() {
        let line = r#"{"timestamp":"2026-12-02 11:23:45.123456+0900","messageType":"Error","eventMessage":"say \"hi\" \u00e9\\x"}"#;
        let e = extract_log_entry(line).unwrap();
        assert_eq!(e.display_time, "12-02 11:23:45");
        assert_eq!(e.full_timestamp, "2026-12-02 11:23:45.123456+0900");
        assert_eq!(e.level, "Error");
        assert_eq!(e.message, "say \"hi\" \u{e9}\\x");
    }

    #[test]
    fn parses_the_pretty_format() {
        let line = r#""timestamp" : "2026-12-02 11:23:45.1+0900", "eventMessage" : "x""#;
        let e = extract_log_entry(line).unwrap();
        assert_eq!(e.display_time, "12-02 11:23:45");
        assert_eq!(e.message, "x");
        assert_eq!(e.level, "");
    }

    /// Only the closing metadata object is skipped, not an entry whose message names
    /// its keys.
    #[test]
    fn keeps_messages_that_mention_count_or_finished() {
        let line = r#"{"timestamp":"2026-12-02 11:23:45.1+0900","eventMessage":"renamed \"count\" and \"finished\"","count":1}"#;
        let e = extract_log_entry(line).unwrap();
        assert_eq!(e.message, r#"renamed "count" and "finished""#);
        assert!(extract_log_entry(r#"{"count":0,"finished":1}"#).is_none());
    }

    #[test]
    fn reads_other_json_layouts_on_one_line() {
        let line = r#"  {"timestamp":"2026-12-02 11:23:45.1+0900","eventMessage":"x"},  "#;
        assert_eq!(extract_log_entry(line).unwrap().message, "x");
        assert!(extract_log_entry("Filtering the log data using \"subsystem == x\"").is_none());
        assert!(extract_log_entry("[").is_none());
        assert!(extract_log_entry("}").is_none());
    }

    #[test]
    fn skips_metadata_and_incomplete_lines() {
        assert!(extract_log_entry(r#"{"count":4,"finished":1}"#).is_none());
        assert!(extract_log_entry(r#"{"timestamp":"2026-12-02 11:23:45"}"#).is_none());
        assert!(extract_log_entry("").is_none());
    }

    #[test]
    fn messages_are_composed_but_keep_compatibility_characters() {
        let nfd = NormalizationTarget::NFD.convert("NFD→NFC: ~/한글 ㈜ ①.txt");
        let line =
            format!(r#"{{"timestamp":"2026-12-02 11:23:45.1+0900","eventMessage":"{nfd}"}}"#);
        let e = extract_log_entry(&line).unwrap();
        assert_eq!(e.message, "NFD→NFC: ~/한글 ㈜ ①.txt");
        // A CJK compatibility ideograph (U+FA19) stays as logged, as in a conversion.
        let nfd = format!("{nfd}\u{FA19}");
        let line =
            format!(r#"{{"timestamp":"2026-12-02 11:23:45.1+0900","eventMessage":"{nfd}"}}"#);
        let e = extract_log_entry(&line).unwrap();
        assert_eq!(e.message, "NFD→NFC: ~/한글 ㈜ ①.txt\u{FA19}");
    }

    /// A stream of `script` run by `sh`, its output read like `log stream`'s.
    fn shell_stream(script: &str) -> (LogStream, Vec<LogEntry>) {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        let (stream, entries) = LogStream::spawn(command, Stdio::null()).unwrap();
        (stream, entries.collect())
    }

    #[test]
    fn a_stream_that_ends_says_how() {
        let (mut stream, entries) = shell_stream(&format!("echo '{LINE}'; exit 3"));
        assert_eq!(entries.len(), 1);
        assert_eq!(stream.end_reason(), "log stream ended (exit status 3)");

        let (mut stream, entries) = shell_stream("exit 0");
        assert!(entries.is_empty());
        assert_eq!(stream.end_reason(), "log stream ended");
    }

    #[test]
    fn a_line_that_is_not_utf8_does_not_end_the_stream() {
        let (_stream, entries) = shell_stream(&format!("printf '\\377\\n'; echo '{LINE}'"));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].message, "hello");
    }

    /// `log` closing its output while it runs on: ended after a short wait.
    #[test]
    fn a_stream_that_closes_its_output_is_ended() {
        let started = Instant::now();
        let (mut stream, entries) = shell_stream("exec sleep 30 >&-");
        assert!(entries.is_empty());
        assert_eq!(stream.end_reason(), "log stream ended (killed by signal 9)");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn no_entries_is_not_an_error() {
        let entries = shell_history(r#"echo '{"count":0,"finished":1}'"#).unwrap();
        assert!(entries.is_empty());
    }
}
