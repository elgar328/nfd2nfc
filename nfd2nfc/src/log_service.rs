use nfd2nfc_core::constants::NFD2NFC_SERVICE_LABEL;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Output, Stdio};
use unicode_normalization::UnicodeNormalization;

/// Log entry with timestamp and message
#[derive(Clone, Debug)]
pub struct LogEntry {
    pub display_time: String,   // UI display: "01-21 11:23:45"
    pub full_timestamp: String, // Query use: "2026-01-21 11:23:45.123456+0900"
    pub message: String,
    pub level: String, // macOS unified log messageType: "Default", "Info", "Debug", "Error", "Fault"
}

/// Events sent from background threads to the main UI thread
pub enum LogEvent {
    Live(LogEntry),
    HistoryChunk { entries: Vec<LogEntry> },
}

/// Extract a JSON string field value from ndjson line
/// Handles both: "field":"value" (ndjson) and "field" : "value" (pretty json)
fn extract_json_field(line: &str, field: &str) -> Option<String> {
    // Try ndjson format first (no spaces): "field":"value"
    let ndjson_prefix = format!("\"{}\":\"", field);
    // Then try pretty json format (with spaces): "field" : "value"
    let pretty_prefix = format!("\"{}\" : \"", field);

    let start = if let Some(idx) = line.find(&ndjson_prefix) {
        idx + ndjson_prefix.len()
    } else {
        line.find(&pretty_prefix)? + pretty_prefix.len()
    };

    // Find the closing quote, handling escaped characters
    let rest = &line[start..];
    let mut end_idx = 0;
    let mut chars = rest.chars().peekable();

    while let Some(c) = chars.next() {
        if c == '\\' {
            // Skip the next character (escaped)
            if let Some(escaped) = chars.next() {
                end_idx += 1 + escaped.len_utf8();
            }
        } else if c == '"' {
            break;
        } else {
            end_idx += c.len_utf8();
        }
    }

    let escaped = &rest[..end_idx];
    // Use serde_json to properly unescape the string
    let json_str = format!("\"{}\"", escaped);
    serde_json::from_str(&json_str).ok()
}

/// Extract LogEntry from a JSON log line
pub fn extract_log_entry(line: &str) -> Option<LogEntry> {
    // Skip metadata lines like {"count":4,"finished":1}
    if line.contains("\"finished\"") || line.contains("\"count\"") {
        return None;
    }

    let full_timestamp = extract_json_field(line, "timestamp")?;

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
    let message: String = extract_json_field(line, "eventMessage")?.nfc().collect();
    let level = extract_json_field(line, "messageType").unwrap_or_default();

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

impl LogStream {
    /// Start streaming. The entries arrive through the returned iterator, which
    /// ends once the stream is dropped. `stderr` is where `log`'s own messages go:
    /// `Stdio::null()` in the TUI (they would garble the screen), inherited by the
    /// CLI (its user should see why the stream ended).
    pub fn start(
        stderr: Stdio,
    ) -> Result<(LogStream, impl Iterator<Item = LogEntry> + Send + 'static), String> {
        let predicate = format!("subsystem == \"{}\"", NFD2NFC_SERVICE_LABEL);
        let mut child = Command::new("log")
            .args(["stream", "--predicate", &predicate, "--style", "ndjson"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .map_err(|e| format!("Failed to start log stream: {e}"))?;
        let stdout = child.stdout.take();
        let stream = LogStream { child };
        let stdout = stdout.ok_or("Failed to capture log stream output")?;
        let entries = BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
            .filter_map(|line| extract_log_entry(&line));
        Ok((stream, entries))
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
    use std::os::unix::process::ExitStatusExt;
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

    #[test]
    fn no_entries_is_not_an_error() {
        let entries = history_from_output(&output(0, r#"{"count":0,"finished":1}"#, "")).unwrap();
        assert!(entries.is_empty());
    }
}
