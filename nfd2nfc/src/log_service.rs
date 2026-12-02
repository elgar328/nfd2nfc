use nfd2nfc_core::constants::NFD2NFC_SERVICE_LABEL;
use std::io::{BufRead, BufReader};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use unicode_normalization::UnicodeNormalization;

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

/// Extract LogEntry from a JSON log line
pub fn extract_log_entry(line: &str) -> Option<LogEntry> {
    let raw = parse_raw_entry(line)?;
    let full_timestamp = raw.timestamp;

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

    // NFC for display (an NFD name shows as decomposed jamo in a terminal); not NFKC,
    // which would also change characters such as `㈜` or `①` in the logged paths.
    let message: String = raw.event_message.nfc().collect();
    let level = raw.message_type.unwrap_or_default();

    Some(LogEntry {
        display_time,
        full_timestamp,
        message,
        level,
    })
}

/// Get log history for a duration (e.g., "5m", "30m", "1h")
pub fn get_log_history(duration: &str) -> Result<Vec<LogEntry>, String> {
    let predicate = format!("subsystem == \"{}\"", NFD2NFC_SERVICE_LABEL);
    let output = Command::new("log")
        .args([
            "show",
            "--predicate",
            &predicate,
            "--last",
            duration,
            "--style",
            "ndjson",
        ])
        .output()
        .map_err(|e| format!("Failed to execute log show command: {}", e))?;
    history_from_output(&output)
}

/// The entries `log show` printed. A failed run is an error only when it printed no
/// entries: whatever it did print is kept (the TUI shows it rather than nothing).
fn history_from_output(output: &Output) -> Result<Vec<LogEntry>, String> {
    let entries: Vec<LogEntry> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(extract_log_entry)
        .collect();
    if !output.status.success() && entries.is_empty() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("log show failed ({})", output.status)
        } else {
            err
        });
    }
    Ok(entries)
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
        let predicate = format!("subsystem == \"{}\"", NFD2NFC_SERVICE_LABEL);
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
    use std::process::ExitStatus;

    fn output(code: i32, stdout: &str, stderr: &str) -> Output {
        Output {
            status: ExitStatus::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    const LINE: &str = r#"{"timestamp":"2026-12-02 11:23:45.123456+0900","messageType":"Default","eventMessage":"hello"}"#;

    #[test]
    fn failed_log_show_is_an_error() {
        let err = history_from_output(&output(
            64,
            "",
            "log: --last parameter must be <num>[s|m|h|d]\n",
        ))
        .unwrap_err();
        assert_eq!(err, "log: --last parameter must be <num>[s|m|h|d]");
        let err = history_from_output(&output(1, "", "")).unwrap_err();
        assert!(err.starts_with("log show failed"), "{err}");
    }

    #[test]
    fn entries_of_a_failed_run_are_kept() {
        let entries = history_from_output(&output(1, LINE, "partial")).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].message, "hello");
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
    fn messages_are_nfc_but_keep_compatibility_characters() {
        let nfd: String = "NFD→NFC: ~/한글 ㈜ ①.txt".nfd().collect();
        let line =
            format!(r#"{{"timestamp":"2026-12-02 11:23:45.1+0900","eventMessage":"{nfd}"}}"#);
        let e = extract_log_entry(&line).unwrap();
        assert_eq!(e.message, "NFD→NFC: ~/한글 ㈜ ①.txt");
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
        let entries = history_from_output(&output(0, r#"{"count":0,"finished":1}"#, "")).unwrap();
        assert!(entries.is_empty());
    }
}
