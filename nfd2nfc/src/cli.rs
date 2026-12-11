use std::fs;
use std::io::Write;
use std::ops::ControlFlow;
use std::path::{Component, Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};

use clap::ValueEnum;
use serde_json::json;
use unicode_width::UnicodeWidthStr;

use nfd2nfc_core::config::{self, Config, PathAction, PathEntry, PathStatus};
use nfd2nfc_core::constants::{
    CONFIG_PATH, HEARTBEAT_NOT_RESPONDING_AGE, HEARTBEAT_PATH, PLIST_PATH,
};
use nfd2nfc_core::normalizer::{self, NormalizationTarget, get_actual_file_name};
use nfd2nfc_core::protect::{PatternStatus, ProtectPattern, ProtectRules};
use nfd2nfc_core::utils::{
    AccessWait, CONFIG_HASH_INVALID, HeartbeatInfo, abbreviate_home_path, count,
    current_config_hash, expand_tilde,
};

use crate::daemon_controller::{self, WatcherStatus};
use crate::log_service;
use crate::version::{self, Update};
use crate::{Command, ConfigAction, LogAction, ProtectAction, WatcherAction};

pub fn run(cmd: Command) -> Result<(), Box<dyn std::error::Error>> {
    match cmd {
        Command::Status { json } => cmd_status(json),
        Command::Watcher { action } => cmd_watcher(action),
        Command::Config { action } => cmd_config(action),
        Command::Convert {
            path,
            mode,
            target,
            no_protect,
            dry_run,
            json,
        } => cmd_convert(&path, mode, target.into(), no_protect, dry_run, json),
        Command::Log { action } => cmd_log(action),
    }
}

// === Status ===

fn cmd_status(json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let report = StatusReport::gather();
    if json {
        println!("{}", report.to_json());
    } else {
        report.write_text(&mut std::io::stdout(), &mut std::io::stderr())?;
    }
    Ok(())
}

/// Path statuses as `(JSON key, text)`, in the order `status` lists them. The keys
/// are the names `path_status_to_str` gives.
const PATH_KINDS: [(&str, &str); 6] = [
    ("active", "active"),
    ("redundant", "redundant"),
    ("duplicate", "duplicate"),
    ("not_found", "not found"),
    ("not_a_directory", "not a directory"),
    ("permission_denied", "permission denied"),
];

/// How many watch paths and protect patterns the config has, by status.
struct ConfigSummary {
    /// Counts in the order of `PATH_KINDS`.
    paths: [u32; PATH_KINDS.len()],
    total: u32,
    protect_total: u32,
    protect_not_found: u32,
    protect_invalid: u32,
}

impl ConfigSummary {
    fn of(config: &Config) -> ConfigSummary {
        let mut paths = [0u32; PATH_KINDS.len()];
        for entry in &config.paths {
            let kind = path_status_to_str(&entry.status);
            if let Some(i) = PATH_KINDS.iter().position(|(key, _)| *key == kind) {
                paths[i] += 1;
            }
        }
        let count_patterns =
            |f: fn(&PatternStatus) -> bool| config.protect.iter().filter(|p| f(&p.status)).count();
        ConfigSummary {
            paths,
            total: config.paths.len() as u32,
            protect_total: config.protect.len() as u32,
            protect_not_found: count_patterns(|s| *s == PatternStatus::NotFound) as u32,
            protect_invalid: count_patterns(|s| matches!(s, PatternStatus::Invalid(_))) as u32,
        }
    }

    fn paths_json(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        map.insert("total".to_string(), json!(self.total));
        for ((key, _), n) in PATH_KINDS.iter().zip(self.paths) {
            map.insert(key.to_string(), json!(n));
        }
        serde_json::Value::Object(map)
    }

    fn protect_json(&self) -> serde_json::Value {
        json!({
            "total": self.protect_total,
            "not_found": self.protect_not_found,
            "invalid": self.protect_invalid,
        })
    }

    fn paths_text(&self) -> String {
        if self.total == 0 {
            return "0 total".to_string();
        }
        let parts: Vec<String> = PATH_KINDS
            .iter()
            .zip(self.paths)
            .filter(|(_, n)| *n > 0)
            .map(|((_, text), n)| format!("{n} {text}"))
            .collect();
        format!("{} total ({})", self.total, parts.join(", "))
    }

    fn protect_text(&self) -> String {
        let mut parts = Vec::new();
        if self.protect_not_found > 0 {
            parts.push(format!("{} not found", self.protect_not_found));
        }
        if self.protect_invalid > 0 {
            parts.push(format!("{} invalid", self.protect_invalid));
        }
        if parts.is_empty() {
            self.protect_total.to_string()
        } else {
            format!("{} ({})", self.protect_total, parts.join(", "))
        }
    }
}

/// Everything `nfd2nfc status` reports.
struct StatusReport {
    watcher_running: bool,
    /// A watch folder it is waiting to open (macOS may be asking for access).
    waiting: Option<AccessWait>,
    /// Running without an event stream (it retries): nothing is watched.
    stream_down: bool,
    /// Its process runs, but its heartbeat stopped (see `WatcherStatus::NotResponding`).
    not_responding: bool,
    binary: String,
    /// The watcher the plist runs (canonical, abbreviated), if the plist names one.
    watcher_binary: Option<String>,
    watcher_binary_exists: bool,
    /// This binary's folder, when the plist runs a watcher other than its sibling.
    mismatch_exe_dir: Option<String>,
    config_path: String,
    config_exists: bool,
    config_applied: &'static str,
    /// Why the config file cannot be read: (short message, with the details).
    config_error: Option<(&'static str, String)>,
    plist_path: String,
    plist_exists: bool,
    /// `None` when the config file cannot be read: its counts are not known.
    summary: Option<ConfigSummary>,
    fda: FdaStatus,
    /// `None` when the check failed or took too long.
    update: Option<Update>,
}

impl StatusReport {
    fn gather() -> StatusReport {
        // First, so that it runs while the rest (the FDA check above all) is gathered.
        let update = start_update_check();
        // One read for everything the heartbeat reports.
        let state = daemon_controller::watcher_state();
        let watcher_running = state.running();
        let not_responding = state.status == WatcherStatus::NotResponding;
        let heartbeat = state.info;
        // The state line of a watcher that does not respond is not current.
        let current = heartbeat.as_ref().filter(|_| !not_responding);
        let waiting = current.and_then(|info| info.waiting.clone());
        let stream_down = waiting.is_none() && current.is_some_and(|i| i.stream_down);
        let binary = std::env::current_exe()
            .ok()
            .and_then(|p| fs::canonicalize(&p).ok().or(Some(p)))
            .map(|p| abbreviate_home_path(&p))
            .unwrap_or_else(|| "unknown".to_string());

        let (watcher_binary, watcher_binary_raw, watcher_binary_exists) =
            get_watcher_binary_from_plist();
        let mismatch_exe_dir = if watcher_binary_exists {
            plist_mismatch(watcher_binary_raw.as_deref())
        } else {
            None
        };

        let (config, config_error) = config::load_config();

        StatusReport {
            watcher_running,
            waiting,
            stream_down,
            not_responding,
            binary,
            watcher_binary,
            watcher_binary_exists,
            mismatch_exe_dir,
            config_path: abbreviate_home_path(&CONFIG_PATH),
            config_exists: CONFIG_PATH.exists(),
            config_applied: config_applied_status(heartbeat.as_ref(), || {
                current_config_hash(&CONFIG_PATH)
            }),
            summary: config_error.is_none().then(|| ConfigSummary::of(&config)),
            config_error: config_error
                .map(|e| (e.user_message(), format!("{} ({})", e.user_message(), e))),
            plist_path: abbreviate_home_path(&PLIST_PATH),
            plist_exists: PLIST_PATH.exists(),
            // FDA check (use raw path for spawning)
            fda: check_fda_via_watcher(&watcher_binary_raw),
            update: update(),
        }
    }

    fn to_json(&self) -> serde_json::Value {
        let (update_status, latest_version) = match &self.update {
            Some(Update::Available(ver)) => ("available", Some(ver.as_str())),
            Some(Update::ComingToHomebrew(ver)) => ("coming_to_homebrew", Some(ver.as_str())),
            Some(Update::UpToDate(ver)) => ("up_to_date", Some(ver.as_str())),
            None => ("unknown", None),
        };
        json!({
            "watcher": if self.watcher_running { "running" } else { "stopped" },
            "waiting_to_open": self.waiting.as_ref().map(|w| json!({
                "path": match w {
                    AccessWait::Folder(path) => Some(abbreviate_home_path(path)),
                    AccessWait::WatchFolders => None,
                },
            })),
            "stream_down": self.stream_down,
            "not_responding": self.not_responding,
            "version": env!("CARGO_PKG_VERSION"),
            "binary": self.binary,
            "watcher_binary": {
                "path": self.watcher_binary,
                "exists": self.watcher_binary_exists,
            },
            "config": {
                "path": self.config_path,
                "exists": self.config_exists,
                "applied": self.config_applied,
                "error": self.config_error.as_ref().map(|(_, detail)| detail),
            },
            "plist": {
                "path": self.plist_path,
                "exists": self.plist_exists,
            },
            "registered_paths": self.summary.as_ref().map(ConfigSummary::paths_json),
            "protect_patterns": self.summary.as_ref().map(ConfigSummary::protect_json),
            "full_disk_access": self.fda.json_str(),
            "update_status": update_status,
            "latest_version": latest_version,
        })
    }

    /// The text report on `out`; the plist mismatch warning goes to `err`.
    fn write_text(&self, out: &mut impl Write, err: &mut impl Write) -> std::io::Result<()> {
        let watcher = match (&self.waiting, self.watcher_running) {
            (_, true) if self.not_responding => format!(
                "running, not responding (no heartbeat for {} s; 'nfd2nfc watcher restart' restarts it)",
                HEARTBEAT_NOT_RESPONDING_AGE.as_secs()
            ),
            (Some(wait), _) => format!(
                "running, waiting to open {} (macOS may be asking for permission)",
                daemon_controller::wait_target(wait)
            ),
            (None, true) if self.stream_down => {
                "running, not watching (event stream failed; retrying)".to_string()
            }
            (None, true) => "running".to_string(),
            (None, false) => "stopped".to_string(),
        };
        writeln!(out, "Watcher:          {watcher}")?;
        writeln!(out, "Version:          {}", env!("CARGO_PKG_VERSION"))?;
        writeln!(out, "Binary:           {}", self.binary)?;

        match &self.watcher_binary {
            Some(p) if self.watcher_binary_exists => {
                writeln!(out, "Watcher binary:   {p}")?;
                // Flush first so the warning follows this line on a shared terminal.
                out.flush()?;
                if let Some(exe_dir) = &self.mismatch_exe_dir {
                    writeln!(
                        err,
                        "  ⚠ Mismatch: this nfd2nfc is at {exe_dir}, but the plist runs a different watcher."
                    )?;
                    writeln!(
                        err,
                        "              Run 'nfd2nfc watcher restart' to update the plist."
                    )?;
                }
            }
            Some(p) => writeln!(out, "Watcher binary:   {p} (not found)")?,
            None if self.plist_exists => {
                writeln!(out, "Watcher binary:   unknown (failed to parse plist)")?
            }
            None => writeln!(out, "Watcher binary:   not registered")?,
        }

        if let Some((message, _)) = &self.config_error {
            writeln!(
                out,
                "Config:           {} (cannot be read: {message}; see 'nfd2nfc config list')",
                self.config_path
            )?;
        } else if self.config_exists {
            writeln!(out, "Config:           {}", self.config_path)?;
        } else {
            writeln!(out, "Config:           not created")?;
        }
        writeln!(out, "Config applied:   {}", self.config_applied)?;

        if self.plist_exists {
            writeln!(out, "Plist:            {}", self.plist_path)?;
        } else {
            writeln!(out, "Plist:            not created")?;
        }

        let (paths, protect) = match &self.summary {
            Some(summary) => (summary.paths_text(), summary.protect_text()),
            None => ("unknown".to_string(), "unknown".to_string()),
        };
        writeln!(out, "Registered paths: {paths}")?;
        writeln!(out, "Protect patterns: {protect}")?;
        writeln!(out, "Full Disk Access: {}", self.fda.text())?;
        match &self.update {
            Some(Update::Available(ver)) => writeln!(out, "Update:           v{ver} available"),
            Some(Update::ComingToHomebrew(ver)) => writeln!(
                out,
                "Update:           v{ver} released (Homebrew update in progress)"
            ),
            Some(Update::UpToDate(_)) => writeln!(out, "Update:           up to date"),
            None => writeln!(out, "Update:           unknown"),
        }
    }
}

/// This binary's folder, when the plist runs a watcher (`plist_raw`) that is not the
/// sibling this binary would write into it (both compared canonicalized).
fn plist_mismatch(plist_raw: Option<&str>) -> Option<String> {
    let sibling = daemon_controller::watcher_binary_path().ok()?;
    let sibling = fs::canonicalize(&sibling).unwrap_or(sibling);
    let plist = fs::canonicalize(plist_raw?).ok()?;
    if sibling == plist {
        return None;
    }
    Some(
        std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(|p| p.display().to_string()))
            .unwrap_or_default(),
    )
}

/// Whether the running watcher has applied the config file as it is now:
/// `yes`, `no` (not read yet, or kept the previous config because the file is
/// invalid), or `unknown` (watcher stopped, or a build that does not report it).
/// `info` is the running watcher's heartbeat (`None` when none runs or it writes an
/// empty one); `current_hash` hashes the config file as it is now.
fn config_applied_status(
    info: Option<&HeartbeatInfo>,
    current_hash: impl FnOnce() -> String,
) -> &'static str {
    let Some(info) = info else {
        return "unknown";
    };
    // An unreadable file hashes like an invalid one, but the watcher did not apply it.
    if info.config_hash == CONFIG_HASH_INVALID {
        return "no";
    }
    if info.config_hash == current_hash() {
        "yes"
    } else {
        "no"
    }
}

/// Start the update check (GitHub, then Homebrew in the time left); the returned
/// function waits for its result, up to `RELEASE_CHECK_TIMEOUT` from now (a
/// backstop: the check itself gives up before then). `None` when the check failed or
/// took too long.
fn start_update_check() -> impl FnOnce() -> Option<Update> {
    let (tx, rx) = std::sync::mpsc::channel();
    let deadline = std::time::Instant::now() + version::RELEASE_CHECK_TIMEOUT;
    std::thread::spawn(move || {
        let _ = tx.send(version::check_update());
    });
    move || {
        rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .ok()
            .flatten()
    }
}

/// Parse watcher binary path from plist XML.
/// Returns (Some(display_path), Some(raw_path_for_fda), exists) or (None, None, false).
/// display_path is canonicalized and abbreviated, raw_path is for spawning --check-fda.
fn get_watcher_binary_from_plist() -> (Option<String>, Option<String>, bool) {
    let Some(raw_path) = daemon_controller::plist_watcher_path() else {
        return (None, None, false);
    };
    let path_buf = Path::new(&raw_path);
    let exists = path_buf.exists();
    let display_path = fs::canonicalize(path_buf)
        .map(|p| abbreviate_home_path(&p))
        .unwrap_or_else(|_| abbreviate_home_path(path_buf));
    (Some(display_path), Some(raw_path), exists)
}

/// launchd label of the one-off FDA check job.
const FDA_CHECK_LABEL: &str = "nfd2nfc-fda-check";

/// Whether the watcher binary has Full Disk Access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FdaStatus {
    Granted,
    NotGranted,
    /// Not checked (no watcher binary), or the check did not finish.
    Unknown,
}

impl FdaStatus {
    /// The `status --json` value.
    fn json_str(self) -> &'static str {
        match self {
            FdaStatus::Granted => "granted",
            FdaStatus::NotGranted => "not_granted",
            FdaStatus::Unknown => "unknown",
        }
    }

    /// The `status` text.
    fn text(self) -> &'static str {
        match self {
            FdaStatus::Granted => "granted",
            FdaStatus::NotGranted => "not granted",
            FdaStatus::Unknown => "unknown",
        }
    }
}

/// Remove the FDA check job from launchd (errors ignored: it may not exist).
fn remove_fda_job() {
    let _ = ProcessCommand::new("launchctl")
        .args(["remove", FDA_CHECK_LABEL])
        .stderr(Stdio::null())
        .stdout(Stdio::null())
        .status();
}

/// How long a `status` run waits for another one's FDA check.
const FDA_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// The result of trying to take a lock file.
enum FileLock {
    /// Taken; released when the file is closed (also when the process is killed).
    Held(#[allow(dead_code)] fs::File),
    /// Another process held it for the whole wait.
    Busy,
    /// The file could not be opened or locked.
    Unavailable,
}

/// Take an exclusive lock on the file at `path` (created as needed), waiting up to
/// `timeout` while another process holds it.
fn lock_file_within(path: &Path, timeout: std::time::Duration) -> FileLock {
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let Ok(file) = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
    else {
        return FileLock::Unavailable;
    };
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match file.try_lock() {
            Ok(()) => return FileLock::Held(file),
            Err(fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(fs::TryLockError::WouldBlock) => return FileLock::Busy,
            Err(fs::TryLockError::Error(_)) => return FileLock::Unavailable,
        }
    }
}

/// Check FDA by running the watcher binary with --check-fda, submitted through
/// launchctl so that it does not inherit the terminal's TCC permissions.
///
/// The job's label is fixed, so that a run cut short leaves a job the next run
/// removes (launchd keeps a submitted job alive after a failure, and the check exits
/// 1 when access is not granted). Runs at the same time would remove or read each
/// other's job, so they take turns by a lock file.
fn check_fda_via_watcher(watcher_path: &Option<String>) -> FdaStatus {
    let path = match watcher_path {
        Some(p) if Path::new(p).exists() => p,
        _ => return FdaStatus::Unknown,
    };

    // Without a lock file (it cannot be created), check unlocked as before.
    let _lock = match lock_file_within(
        &HEARTBEAT_PATH.with_file_name("fda-check.lock"),
        FDA_LOCK_WAIT,
    ) {
        FileLock::Busy => return FdaStatus::Unknown,
        lock => lock,
    };

    // Clean up any leftover job from a previous run.
    remove_fda_job();

    // Submit via launchd (doesn't inherit terminal TCC)
    let submit_status = ProcessCommand::new("launchctl")
        .args(["submit", "-l", FDA_CHECK_LABEL, "--", path, "--check-fda"])
        .stderr(Stdio::null())
        .stdout(Stdio::null())
        .status();

    match submit_status {
        Ok(status) if status.success() => {}
        _ => return FdaStatus::Unknown,
    }

    // Poll for completion (max 1 second, 50ms intervals)
    let result = poll_fda_result();
    remove_fda_job();
    result
}

/// Poll `launchctl list` for the FDA check job's result (see `parse_fda_status`).
fn poll_fda_result() -> FdaStatus {
    let max_attempts = 20; // 20 * 50ms = 1 second
    for _ in 0..max_attempts {
        std::thread::sleep(std::time::Duration::from_millis(50));

        let output = match ProcessCommand::new("launchctl")
            .args(["list", FDA_CHECK_LABEL])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
        {
            Ok(o) if o.status.success() => o,
            _ => continue,
        };
        if let Some(result) = parse_fda_status(&String::from_utf8_lossy(&output.stdout)) {
            return result;
        }
    }

    FdaStatus::Unknown
}

/// The FDA check's result from `launchctl list <label>` output, or `None` while it
/// has not finished. Output format:
/// ```text
/// {
///     "PID" = 12345;             ← present only while running
///     "LastExitStatus" = 256;    ← present after completion
///     ...
/// };
/// ```
/// `LastExitStatus` is a wait status: the exit code shifted left by 8 bits (256 =
/// exit code 1), or the signal number in the low bits if the check was killed.
fn parse_fda_status(list: &str) -> Option<FdaStatus> {
    if list.contains("\"PID\"") {
        return None;
    }
    let raw: i32 = list
        .lines()
        .find(|line| line.contains("\"LastExitStatus\""))?
        .split('=')
        .nth(1)?
        .trim()
        .trim_end_matches(';')
        .trim()
        .parse()
        .ok()?;
    Some(if raw & 0x7f != 0 {
        // Killed by a signal: the check did not finish.
        FdaStatus::Unknown
    } else {
        match raw >> 8 {
            0 => FdaStatus::Granted,
            1 => FdaStatus::NotGranted,
            _ => FdaStatus::Unknown,
        }
    })
}

// === Watcher ===

/// Prepare the plist, then start or restart the watcher with `then`. Preparing it may
/// already load the service (no plist yet, a first legacy migration or a loaded
/// legacy service, or a running watcher whose plist or version changed); then only
/// the start is confirmed, since loading it again would stop the one starting. `what`
/// names the step in errors.
fn prepare_then(then: fn() -> Result<(), String>, what: &str) -> Result<(), String> {
    let update = daemon_controller::ensure_plist_up_to_date()
        .map_err(|e| format!("Failed to prepare plist: {}", e))?;
    if let Some(warning) = &update.warning {
        eprintln!("Warning: {warning}");
    }
    if update.loaded {
        daemon_controller::confirm_watcher_started()
    } else {
        then()
    }
    .map_err(|e| format!("Failed to {what} watcher: {e}"))
}

fn cmd_watcher(action: WatcherAction) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        WatcherAction::Start => {
            match daemon_controller::watcher_state().status {
                WatcherStatus::Running => {
                    println!("Watcher is already running.");
                    return Ok(());
                }
                WatcherStatus::NotResponding => {
                    return Err("Watcher is running but not responding; restart it with 'nfd2nfc watcher restart'.".into());
                }
                WatcherStatus::Stopped => {}
            }
            prepare_then(daemon_controller::try_start_watcher, "start")?;
            println!("Watcher started.");
        }
        WatcherAction::Stop => {
            if !daemon_controller::watcher_present() {
                println!("Watcher is not running.");
                return Ok(());
            }
            daemon_controller::stop_watcher()
                .map_err(|e| format!("Failed to stop watcher: {}", e))?;
            println!("Watcher stopped.");
        }
        WatcherAction::Restart => {
            // A watcher that does not respond, or one launchd still has but without a
            // heartbeat (crashing), is restarted too, as `watcher stop` would stop it.
            if !daemon_controller::watcher_present() {
                prepare_then(daemon_controller::try_start_watcher, "start")?;
                println!("Watcher started.");
                return Ok(());
            }
            prepare_then(daemon_controller::try_restart_watcher, "restart")?;
            println!("Watcher restarted.");
        }
    }
    Ok(())
}

// === Config ===

fn cmd_config(action: ConfigAction) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        ConfigAction::List { json } => cmd_config_list(json),
        ConfigAction::Add {
            path,
            action,
            dry_run,
            json,
        } => cmd_config_add(&path, action.into(), dry_run, json),
        ConfigAction::Remove {
            index,
            dry_run,
            json,
        } => cmd_config_remove(index, dry_run, json),
        ConfigAction::Protect { action } => cmd_config_protect(action),
        ConfigAction::Check { paths, json } => cmd_config_check(&paths, json),
    }
}

/// Describe an entry as `#<n> <action> <path>` (numbered like `config list`).
fn entry_label(config: &Config, index: usize) -> String {
    let e = &config.paths[index];
    format!(
        "#{} {} {}",
        index + 1,
        e.action.config_str(),
        abbreviate_path_str(&e.raw)
    )
}

fn cmd_config_check(paths: &[String], json: bool) -> Result<(), Box<dyn std::error::Error>> {
    use nfd2nfc_core::config::{Decision, explain, nearest_device, resolve_check_path};

    // With a broken file the watcher keeps an earlier config, which is not known here.
    let config = match config::load_config() {
        (config, None) => config,
        (_, Some(e @ config::ConfigError::TooNew(_))) => {
            return Err(format!("{} ({}). Upgrade nfd2nfc first.", e.user_message(), e).into());
        }
        (_, Some(e)) => {
            return Err(format!(
                "{} ({}). Fix {} first.",
                e.user_message(),
                e,
                abbreviate_home_path(&CONFIG_PATH)
            )
            .into());
        }
    };
    let mut results = Vec::new();
    for raw in paths {
        let mut path = resolve_check_path(raw);
        // Judge the name as stored (the watcher sees that), not as typed: the volume
        // finds an NFD name typed in NFC and the other way round. Only the name is
        // swapped (not `normalizer::stored_path`): the path may not exist yet.
        if path.file_name().is_some()
            && let Ok(stored) = get_actual_file_name(&path)
        {
            path.set_file_name(stored);
        }
        let nfd = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| !nfd2nfc_core::is_composed(n));
        let decision = explain(&path, &config, nearest_device(&path));
        if json {
            let (kind, entry, pattern) = match &decision {
                Decision::Convert { entry } => ("convert", Some(*entry), None),
                Decision::Protected { entry, pattern } => {
                    ("protected", Some(*entry), Some(pattern.clone()))
                }
                Decision::Excluded { entry } => ("excluded", Some(*entry), None),
                Decision::ContainsEntryPath { entry } => {
                    ("contains_entry_path", Some(*entry), None)
                }
                Decision::OtherVolume { entry } => ("other_volume", Some(*entry), None),
                Decision::NotWatched => ("not_watched", None, None),
            };
            results.push(json!({
                "path": abbreviate_home_path(&path),
                "decision": kind,
                "entry_index": entry.map(|i| i + 1),
                "entry_path": entry.map(|i| abbreviate_path_str(&config.paths[i].raw)),
                "pattern": pattern,
                "nfd": nfd,
            }));
        } else {
            let text = match &decision {
                Decision::Convert { entry } if nfd => {
                    format!(
                        "will be converted (name is NFD; {})",
                        entry_label(&config, *entry)
                    )
                }
                Decision::Convert { entry } => {
                    format!(
                        "watched, name needs no conversion ({})",
                        entry_label(&config, *entry)
                    )
                }
                Decision::Protected { entry, pattern } => format!(
                    "protected by \"{}\" (inside {})",
                    pattern,
                    entry_label(&config, *entry)
                ),
                Decision::Excluded { entry } => {
                    format!("excluded ({})", entry_label(&config, *entry))
                }
                Decision::ContainsEntryPath { entry } => format!(
                    "not renamed: it is or contains a configured path ({})",
                    entry_label(&config, *entry)
                ),
                Decision::OtherVolume { entry } => format!(
                    "not converted: on a different volume from {}; add a folder on that volume (e.g. where it is mounted) as its own watch entry to convert it",
                    entry_label(&config, *entry)
                ),
                Decision::NotWatched => "not watched".to_string(),
            };
            println!("{}: {}", abbreviate_home_path(&path), text);
        }
    }
    if json {
        println!("{}", serde_json::Value::Array(results));
    }
    Ok(())
}

/// Load the config for a command that reads it. A load error is reported as a warning.
fn load_config_for_read() -> Config {
    let (config, err) = config::load_config();
    if let Some(e) = err {
        eprintln!("Warning: {} ({})", e.user_message(), e);
    }
    config
}

/// Protect rules for a conversion with protection. Refuses when the config cannot be
/// read: the default patterns would leave out the user's own.
fn protect_rules_for_convert() -> Result<ProtectRules, String> {
    config::load_protect_rules().map_err(|e| {
        let hint = match e {
            config::ConfigError::TooNew(_) => "Upgrade nfd2nfc".to_string(),
            _ => format!("Fix {}", abbreviate_home_path(&CONFIG_PATH)),
        };
        format!(
            "{}. {hint}, or use --no-protect to convert without protect patterns.",
            e.describe()
        )
    })
}

/// Load the config for a command that modifies and saves it.
/// Refuses on a load error so that a broken file is never overwritten.
fn load_config_for_edit() -> Result<Config, Box<dyn std::error::Error>> {
    match config::load_config() {
        (config, None) => Ok(config),
        (_, Some(e @ config::ConfigError::TooNew(_))) => Err(format!(
            "{} ({}). Upgrade nfd2nfc to change it.",
            e.user_message(),
            e
        )
        .into()),
        (_, Some(e)) => Err(format!(
            "{} ({}). Fix {} before changing it.",
            e.user_message(),
            e,
            abbreviate_home_path(&CONFIG_PATH)
        )
        .into()),
    }
}

fn path_status_to_str(status: &PathStatus) -> &'static str {
    match status {
        PathStatus::Active => "active",
        PathStatus::Redundant(_) => "redundant",
        PathStatus::Duplicate(_) => "duplicate",
        PathStatus::NotFound => "not_found",
        PathStatus::NotADirectory => "not_a_directory",
        PathStatus::PermissionDenied => "permission_denied",
    }
}

/// The note shown after an entry's status, if any. `label(i)` names the entry at index
/// `i` that the note refers to (see `list_label`).
fn path_status_note(entry: &PathEntry, label: &dyn Fn(usize) -> String) -> Option<String> {
    match &entry.status {
        PathStatus::Active => entry
            .other_volume_in
            .map(|idx| format!("on another volume inside {}", label(idx))),
        PathStatus::Redundant(idx) => Some(format!("covered by {}", label(*idx))),
        PathStatus::Duplicate(idx) => Some(format!("same path as {}", label(*idx))),
        PathStatus::NotFound => Some("path does not exist".to_string()),
        PathStatus::NotADirectory => Some("path is not a directory".to_string()),
        PathStatus::PermissionDenied => Some("permission denied".to_string()),
    }
}

/// Names an entry by its number in `paths` and its path: `#2: ~/a`.
fn list_label(paths: &[PathEntry]) -> impl Fn(usize) -> String + '_ {
    |i| format!("#{}: {}", i + 1, abbreviate_path_str(&paths[i].raw))
}

/// For a dry run: names an entry of the changed list `after` by its number in the
/// list as it is now (`map`, see `index_before`), or as the new entry.
fn current_label<'a>(
    after: &'a [PathEntry],
    map: &'a [Option<usize>],
) -> impl Fn(usize) -> String + 'a {
    |i| {
        let path = abbreviate_path_str(&after[i].raw);
        match map[i] {
            Some(j) => format!("#{}: {path}", j + 1),
            None => format!("the new entry: {path}"),
        }
    }
}

/// `note` in parentheses after `gap`, or nothing.
fn note_suffix(note: Option<String>, gap: &str) -> String {
    note.map(|n| format!("{gap}({n})")).unwrap_or_default()
}

fn abbreviate_path_str(path: &str) -> String {
    abbreviate_home_path(Path::new(path))
}

/// An entry as JSON, numbered `index + 1`, with its note (see `path_status_note`).
fn entry_to_json(index: usize, entry: &PathEntry, note: Option<String>) -> serde_json::Value {
    json!({
        "index": index + 1,
        "path": abbreviate_path_str(&entry.raw),
        "action": entry.action.config_str(),
        "status": path_status_to_str(&entry.status),
        "note": note,
    })
}

/// A status with the entry it refers to (the covering, duplicated or outer entry)
/// given by its index in the list before the change (`Some(None)`: the new entry), so
/// statuses can be compared between lists whose order differs.
#[derive(PartialEq)]
struct StatusKey {
    status: &'static str,
    refers_to: Option<Option<usize>>,
}

/// `entry`'s status key; `index_before` maps an index in `entry`'s list to the list
/// before the change (see `index_before`).
fn status_key(entry: &PathEntry, index_before: &[Option<usize>]) -> StatusKey {
    let refers_to = match entry.status {
        PathStatus::Redundant(i) | PathStatus::Duplicate(i) => Some(i),
        PathStatus::Active => entry.other_volume_in,
        _ => None,
    };
    StatusKey {
        status: path_status_to_str(&entry.status),
        refers_to: refers_to.map(|i| index_before[i]),
    }
}

/// The status keys of the list before a change.
fn snapshot_statuses(paths: &[PathEntry]) -> Vec<StatusKey> {
    let same: Vec<Option<usize>> = (0..paths.len()).map(Some).collect();
    paths.iter().map(|e| status_key(e, &same)).collect()
}

/// For each entry of the changed and re-sorted list, its index in the list before the
/// change, or `None` for a newly added entry. `order` is what
/// `refresh_statuses_tracked` returned; `origin` maps a position in the list it sorted
/// to the list before the change. Entries are followed by position, not by their text,
/// which two entries can share.
fn index_before(order: &[usize], origin: impl Fn(usize) -> Option<usize>) -> Vec<Option<usize>> {
    order.iter().map(|&k| origin(k)).collect()
}

/// Indices (in `after`) of the entries that were there before (`map`, see
/// `index_before`) and whose status changed.
fn affected_indices(
    before: &[StatusKey],
    after: &[PathEntry],
    map: &[Option<usize>],
) -> Vec<usize> {
    (0..after.len())
        .filter(|&i| map[i].is_some_and(|j| before[j] != status_key(&after[i], map)))
        .collect()
}

/// Affected entries of a dry run as JSON, numbered as they are now.
fn affected_entries_json(
    affected: &[usize],
    after: &[PathEntry],
    map: &[Option<usize>],
) -> Vec<serde_json::Value> {
    let label = current_label(after, map);
    affected
        .iter()
        .filter_map(|&i| {
            let note = path_status_note(&after[i], &label);
            Some(entry_to_json(map[i]?, &after[i], note))
        })
        .collect()
}

/// Affected entries of a dry run, numbered as they are now.
fn print_affected_entries(affected: &[usize], after: &[PathEntry], map: &[Option<usize>]) {
    if affected.is_empty() {
        println!("  No existing entries affected.");
        return;
    }
    let label = current_label(after, map);
    println!("  Affected entries:");
    for &i in affected {
        let Some(j) = map[i] else { continue };
        let e = &after[i];
        println!(
            "    #{}: {} → {}{}",
            j + 1,
            abbreviate_path_str(&e.raw),
            path_status_to_str(&e.status),
            note_suffix(path_status_note(e, &label), " "),
        );
    }
}

/// `  → Status: <status> (<note>)`, after the line naming an added entry.
fn print_status_line(entry: &PathEntry, note: Option<String>) {
    println!(
        "  → Status: {}{}",
        path_status_to_str(&entry.status),
        note_suffix(note, " ")
    );
}

fn cmd_config_list(json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let config = load_config_for_read();

    if json {
        let entries: Vec<serde_json::Value> = config
            .paths
            .iter()
            .enumerate()
            .map(|(i, entry)| {
                entry_to_json(
                    i,
                    entry,
                    path_status_note(entry, &list_label(&config.paths)),
                )
            })
            .collect();
        println!("{}", json!(entries));
    } else {
        if config.paths.is_empty() {
            println!("No paths configured.");
            return Ok(());
        }
        let label = list_label(&config.paths);
        for (i, entry) in config.paths.iter().enumerate() {
            println!(
                "#{:<3} {}  {}  {}{}",
                i + 1,
                abbreviate_path_str(&entry.raw),
                entry.action.config_str(),
                path_status_to_str(&entry.status),
                note_suffix(path_status_note(entry, &label), "  "),
            );
        }
    }

    Ok(())
}

/// `path` (absolute) without `.` and `..` components and without a trailing `/`, so
/// the entry still names the same folder after a folder the typed path passes
/// through before a `..` is removed. A `..` drops the component before it, even one
/// that does not exist or is not a folder (where the file system would fail). Only a
/// symlink on the way to a `..` (the file system would go to the parent of its
/// target) keeps `path` as it is.
fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                let through_symlink = out.ancestors().any(|prefix| {
                    fs::symlink_metadata(prefix).is_ok_and(|m| m.file_type().is_symlink())
                });
                if through_symlink {
                    return path.to_path_buf();
                }
                // At `/` this does nothing, as `/..` is `/`.
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

/// `config add --action`: what to do with the path (the names used in the config file).
#[derive(Clone, Copy, ValueEnum)]
#[value(rename_all = "snake_case")]
pub(crate) enum ActionArg {
    Watch,
    WatchTopLevel,
    Exclude,
}

impl From<ActionArg> for PathAction {
    fn from(a: ActionArg) -> PathAction {
        match a {
            ActionArg::Watch => PathAction::Watch,
            ActionArg::WatchTopLevel => PathAction::WatchTopLevel,
            ActionArg::Exclude => PathAction::Exclude,
        }
    }
}

fn cmd_config_add(
    path: &str,
    action_val: PathAction,
    dry_run: bool,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = load_config_for_edit()?;

    if path.is_empty() {
        return Err("The path is empty".into());
    }
    // Relative paths are taken from the current directory here; the config keeps
    // absolute paths only, without `.`, `..` or a trailing `/` where it can.
    let expanded = normalize_lexically(&std::path::absolute(expand_tilde(path))?);
    let raw = expanded.to_string_lossy().to_string();
    if let Some(i) = config.find_path(&raw) {
        return Err(format!(
            "Path already configured as #{}: {}",
            i + 1,
            abbreviate_path_str(&config.paths[i].raw)
        )
        .into());
    }

    let before = snapshot_statuses(&config.paths);
    let count_before = config.paths.len();
    config.paths.push(PathEntry::new(expanded, action_val));
    let order = config.refresh_statuses_tracked();
    // The new entry was pushed last; the others keep their index from before.
    let map = index_before(&order, |k| (k < count_before).then_some(k));

    // Paths are kept sorted, so look the new entry up again.
    let new_idx = map
        .iter()
        .position(Option::is_none)
        .unwrap_or(config.paths.len() - 1);
    let new_entry = &config.paths[new_idx];

    if dry_run {
        // Other entries are numbered as they are now (the numbers `config remove`
        // takes); the new entry's `index` is the one it will get.
        let affected = affected_indices(&before, &config.paths, &map);
        let note = path_status_note(new_entry, &current_label(&config.paths, &map));

        if json {
            let added_json = entry_to_json(new_idx, new_entry, note);
            let affected_json = affected_entries_json(&affected, &config.paths, &map);
            println!(
                "{}",
                json!({"would_add": added_json, "affected": affected_json})
            );
        } else {
            println!(
                "[dry-run] Would add: {} ({})",
                abbreviate_path_str(&raw),
                action_val.config_str(),
            );
            print_status_line(new_entry, note);
            print_affected_entries(&affected, &config.paths, &map);
        }
    } else {
        config.save_to_file(&CONFIG_PATH)?;
        let note = path_status_note(new_entry, &list_label(&config.paths));

        if json {
            println!(
                "{}",
                json!({"added": entry_to_json(new_idx, new_entry, note)})
            );
        } else {
            println!(
                "Added: {} ({})",
                abbreviate_path_str(&raw),
                action_val.config_str(),
            );
            // Say when the new entry is not simply active (not found, covered, …).
            if note.is_some() {
                print_status_line(new_entry, note);
            }
        }
    }

    Ok(())
}

/// `config remove <INDEX>`: an entry number as `config list` shows it (from 1).
pub(crate) fn parse_index(s: &str) -> Result<usize, String> {
    match s.parse::<usize>() {
        Ok(n) if n >= 1 => Ok(n),
        _ => Err("expected an entry number from 'nfd2nfc config list' (1 or greater)".to_string()),
    }
}

fn cmd_config_remove(
    index: usize,
    dry_run: bool,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = load_config_for_edit()?;
    // At least 1 (`parse_index`).
    let idx = index - 1;

    if idx >= config.paths.len() {
        return Err(format!(
            "Index {} out of range. {} configured.",
            index,
            count(config.paths.len(), "path")
        )
        .into());
    }

    let before = snapshot_statuses(&config.paths);
    let removed_json = entry_to_json(
        idx,
        &config.paths[idx],
        path_status_note(&config.paths[idx], &list_label(&config.paths)),
    );
    let removed = config.paths.remove(idx);
    let order = config.refresh_statuses_tracked();

    if dry_run {
        // Entries after the removed one moved up by one.
        let map = index_before(&order, |k| Some(if k < idx { k } else { k + 1 }));
        let affected = affected_indices(&before, &config.paths, &map);

        if json {
            let affected_json = affected_entries_json(&affected, &config.paths, &map);
            println!(
                "{}",
                json!({"would_remove": removed_json, "affected": affected_json})
            );
        } else {
            println!(
                "[dry-run] Would remove #{}: {} ({})",
                index,
                abbreviate_path_str(&removed.raw),
                removed.action.config_str(),
            );
            print_affected_entries(&affected, &config.paths, &map);
        }
    } else {
        config.save_to_file(&CONFIG_PATH)?;

        if json {
            println!("{}", json!({"removed": removed_json}));
        } else {
            println!("Removed #{}: {}", index, abbreviate_path_str(&removed.raw));
        }
    }

    Ok(())
}

// === Protect patterns ===

fn cmd_config_protect(action: ProtectAction) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        ProtectAction::List { json } => cmd_protect_list(json),
        ProtectAction::Add {
            pattern,
            dry_run,
            json,
        } => cmd_protect_add(&pattern, dry_run, json),
        ProtectAction::Remove {
            pattern,
            dry_run,
            json,
        } => cmd_protect_remove(&pattern, dry_run, json),
        ProtectAction::Reset { dry_run, json } => cmd_protect_reset(dry_run, json),
    }
}

fn pattern_status_to_str(status: &PatternStatus) -> &'static str {
    match status {
        PatternStatus::Active => "active",
        PatternStatus::NotFound => "not_found",
        PatternStatus::Duplicate => "duplicate",
        PatternStatus::Invalid(_) => "invalid",
    }
}

fn pattern_note(p: &ProtectPattern) -> Option<String> {
    match p.status {
        PatternStatus::Active => None,
        PatternStatus::NotFound => {
            Some("path does not exist; protected if it is created later".to_string())
        }
        PatternStatus::Duplicate => Some("same as another pattern".to_string()),
        PatternStatus::Invalid(e) => Some(e.to_string()),
    }
}

fn pattern_kind_str(p: &ProtectPattern) -> &'static str {
    p.valid_kind().map(|k| k.as_str()).unwrap_or("-")
}

fn pattern_to_json(p: &ProtectPattern) -> serde_json::Value {
    json!({
        "pattern": p.raw,
        "type": p.valid_kind().map(|k| k.as_str()),
        "status": pattern_status_to_str(&p.status),
        "note": pattern_note(p),
    })
}

/// One `config protect list` line, the pattern padded to `width` terminal columns
/// (wide characters take two, combining marks none).
fn pattern_line(p: &ProtectPattern, width: usize) -> String {
    let pad = " ".repeat(width.saturating_sub(p.raw.width()));
    format!(
        "{}{pad}  {:<4}  {}{}",
        p.raw,
        pattern_kind_str(p),
        pattern_status_to_str(&p.status),
        note_suffix(pattern_note(p), "  "),
    )
}

fn print_patterns(patterns: &[ProtectPattern]) {
    let width = patterns.iter().map(|p| p.raw.width()).max().unwrap_or(0);
    for p in patterns {
        println!("{}", pattern_line(p, width));
    }
}

fn cmd_protect_list(json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let config = load_config_for_read();
    if json {
        let list: Vec<serde_json::Value> = config.protect.iter().map(pattern_to_json).collect();
        println!("{}", json!(list));
    } else if config.protect.is_empty() {
        println!("No protect patterns configured.");
    } else {
        print_patterns(&config.protect);
    }
    Ok(())
}

fn cmd_protect_add(
    pattern: &str,
    dry_run: bool,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Resolved, so a path that leads to the root folder ("/Users/..") is refused too.
    let candidate = ProtectPattern::new(pattern);
    if let PatternStatus::Invalid(e) = candidate.status {
        return Err(format!("Invalid pattern '{}': {}", pattern.trim(), e).into());
    }
    let mut config = load_config_for_edit()?;
    if let Some(i) = config.find_pattern(pattern, None) {
        return Err(format!("Pattern already exists: {}", config.protect[i].raw).into());
    }

    config.protect.push(candidate);
    config.refresh_statuses();
    let added = config
        .find_pattern(pattern, None)
        .map(|i| config.protect[i].clone())
        .ok_or("Failed to add pattern")?;

    if dry_run {
        if json {
            println!("{}", json!({"would_add": pattern_to_json(&added)}));
        } else {
            println!(
                "[dry-run] Would add: {} ({})",
                added.raw,
                pattern_kind_str(&added)
            );
            if let Some(n) = pattern_note(&added) {
                println!("  Note: {}", n);
            }
        }
    } else {
        config.save_to_file(&CONFIG_PATH)?;
        if json {
            println!("{}", json!({"added": pattern_to_json(&added)}));
        } else {
            println!("Added: {} ({})", added.raw, pattern_kind_str(&added));
            if let Some(n) = pattern_note(&added) {
                println!("  Note: {}", n);
            }
        }
    }
    Ok(())
}

fn cmd_protect_remove(
    pattern: &str,
    dry_run: bool,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = load_config_for_edit()?;
    let target = ProtectPattern::new(pattern);
    let trimmed = pattern.trim();
    let (removed, kept): (Vec<ProtectPattern>, Vec<ProtectPattern>) = config
        .protect
        .iter()
        .cloned()
        .partition(|p| p.same_as(&target) || p.raw == trimmed);
    if removed.is_empty() {
        return Err(format!("Pattern not found: {}", trimmed).into());
    }
    let removed_json: Vec<serde_json::Value> = removed.iter().map(pattern_to_json).collect();
    let removed_raws: Vec<&str> = removed.iter().map(|p| p.raw.as_str()).collect();

    if dry_run {
        if json {
            println!("{}", json!({"would_remove": removed_json}));
        } else {
            println!("[dry-run] Would remove: {}", removed_raws.join(", "));
        }
    } else {
        config.protect = kept;
        config.refresh_statuses();
        config.save_to_file(&CONFIG_PATH)?;
        if json {
            println!("{}", json!({"removed": removed_json}));
        } else {
            println!("Removed: {}", removed_raws.join(", "));
        }
    }
    Ok(())
}

fn cmd_protect_reset(dry_run: bool, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = load_config_for_edit()?;
    config.reset_protect_patterns();
    let list: Vec<serde_json::Value> = config.protect.iter().map(pattern_to_json).collect();

    if dry_run {
        if json {
            println!("{}", json!({"would_set": list}));
        } else {
            println!(
                "[dry-run] Would replace all patterns with the {} defaults:",
                config.protect.len()
            );
            print_patterns(&config.protect);
        }
    } else {
        config.save_to_file(&CONFIG_PATH)?;
        if json {
            println!("{}", json!({"patterns": list}));
        } else {
            println!(
                "Protect patterns reset to the {} defaults.",
                config.protect.len()
            );
        }
    }
    Ok(())
}

// === Convert ===

/// `convert --mode`: what to convert.
#[derive(Clone, Copy, ValueEnum)]
#[value(rename_all = "snake_case")]
pub(crate) enum ConvertMode {
    /// The item's own name
    Name,
    /// The names directly inside the folder
    TopLevel,
    /// All names below the folder
    Recursive,
}

/// `convert --target`: the normalization form names are converted to.
#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum TargetArg {
    Nfc,
    Nfd,
}

impl From<TargetArg> for NormalizationTarget {
    fn from(t: TargetArg) -> NormalizationTarget {
        match t {
            TargetArg::Nfc => NormalizationTarget::NFC,
            TargetArg::Nfd => NormalizationTarget::NFD,
        }
    }
}

/// The error for a path `convert` cannot read, naming it as typed.
fn path_error(path: &str, e: &std::io::Error) -> String {
    match e.raw_os_error() {
        // Gone, or a file where a folder was expected on the way.
        Some(libc::ENOENT | libc::ENOTDIR) => format!("Path does not exist: {path}"),
        _ => format!("Cannot access {path}: {e}"),
    }
}

fn cmd_convert(
    path: &str,
    mode_val: ConvertMode,
    target_val: NormalizationTarget,
    no_protect: bool,
    dry_run: bool,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let expanded = expand_tilde(path);

    // Name mode renames a symlink itself, so a link to a missing item counts too;
    // folder modes work on what the path leads to.
    let meta = match mode_val {
        ConvertMode::Name => fs::symlink_metadata(&expanded),
        ConvertMode::TopLevel | ConvertMode::Recursive => fs::metadata(&expanded),
    }
    .map_err(|e| path_error(path, &e))?;
    if !matches!(mode_val, ConvertMode::Name) && !meta.is_dir() {
        return Err(
            format!("Not a directory: {path}; use --mode name to convert its own name").into(),
        );
    }

    // With protection, a target that is protected or lies inside a protected location
    // is refused (judged from the watched folder that contains it, otherwise from
    // `/`), and folder conversions skip the protected items below it.
    let rules = if no_protect {
        ProtectRules::empty()
    } else {
        protect_rules_for_convert()?
    };
    let path_val = match mode_val {
        ConvertMode::Name => expanded,
        ConvertMode::TopLevel | ConvertMode::Recursive => {
            fs::canonicalize(&expanded).map_err(|e| path_error(path, &e))?
        }
    };

    let outcome = run_conversion(&path_val, path, mode_val, target_val, &rules, dry_run)?;
    if json {
        let key = if dry_run {
            "would_convert"
        } else {
            "converted"
        };
        println!(
            "{}",
            json!({
                "target": target_val.to_string().to_lowercase(),
                key: outcome.items,
                "count": outcome.items.len(),
                "errors": json_errors(&outcome.errors),
                "skipped": outcome.skipped,
                "not_downloaded": outcome.not_downloaded,
            })
        );
    } else {
        print_report(target_val, &outcome.items, &outcome.errors, dry_run);
        print_skipped(&outcome.skipped, &outcome.not_downloaded);
    }
    conversion_result(outcome.errors.len(), dry_run)
}

/// What a conversion did, or what its dry run would do.
struct Outcome {
    /// Converted items as they are named now, or for a dry run, the items that would
    /// be converted as they are named now (both by their real path).
    items: Vec<String>,
    errors: Vec<normalizer::ConversionError>,
    /// Protected items left out.
    skipped: Vec<String>,
    /// Folders left out because their contents are not downloaded.
    not_downloaded: Vec<String>,
}

/// Convert `path` (or with `dry_run`, find what would be converted: folder modes walk
/// exactly as the conversion does, without renaming). A protected target is refused,
/// named as `typed`.
fn run_conversion(
    path: &Path,
    typed: &str,
    mode: ConvertMode,
    target: NormalizationTarget,
    rules: &ProtectRules,
    dry_run: bool,
) -> Result<Outcome, Box<dyn std::error::Error>> {
    let shown = |r: &normalizer::ConversionResult| {
        abbreviate_home_path(if dry_run { &r.from } else { &r.to })
    };
    let recursive = match mode {
        ConvertMode::Name => {
            let result = if dry_run {
                normalizer::preview_single_file(path, target, rules)
            } else {
                normalizer::normalize_single_file(path, target, rules)
            };
            let (items, errors) = match result {
                Ok(result) => (result.iter().map(shown).collect(), Vec::new()),
                Err(normalizer::NormalizerError::Protected {
                    pattern, inside, ..
                }) => return Err(protected_refusal(typed, &pattern, inside).into()),
                Err(e) => (Vec::new(), vec![single_error(path, e)]),
            };
            return Ok(Outcome {
                items,
                errors,
                skipped: Vec::new(),
                not_downloaded: Vec::new(),
            });
        }
        ConvertMode::TopLevel => false,
        ConvertMode::Recursive => true,
    };
    let result = match normalizer::normalize_directory(path, recursive, target, rules, dry_run) {
        Err(normalizer::NormalizerError::Protected {
            pattern, inside, ..
        }) => return Err(protected_refusal(typed, &pattern, inside).into()),
        result => result?,
    };
    Ok(Outcome {
        items: result.converted.iter().map(shown).collect(),
        errors: result.errors,
        skipped: display_paths(&result.skipped),
        not_downloaded: display_paths(&result.not_downloaded),
    })
}

/// Why a protected target is not converted, and how to convert it anyway.
fn protected_refusal(typed: &str, pattern: &str, inside: bool) -> String {
    format!(
        "{typed} is {} \"{}\"; use --no-protect to convert it",
        normalizer::protected_by(inside),
        nfd2nfc_core::compose(pattern)
    )
}

fn print_skipped(skipped: &[String], not_downloaded: &[String]) {
    if !skipped.is_empty() {
        println!("Skipped {}:", count(skipped.len(), "protected item"));
        for p in skipped {
            println!("  {}", p);
        }
    }
    if !not_downloaded.is_empty() {
        println!(
            "Skipped {} whose contents are not downloaded:",
            count(not_downloaded.len(), "folder")
        );
        for p in not_downloaded {
            println!("  {}", p);
        }
    }
}

fn display_paths(paths: &[PathBuf]) -> Vec<String> {
    paths.iter().map(|p| abbreviate_home_path(p)).collect()
}

fn json_errors(errors: &[normalizer::ConversionError]) -> Vec<serde_json::Value> {
    errors
        .iter()
        .map(|e| {
            json!({
                "path": abbreviate_home_path(&e.path),
                "error": e.error.to_string(),
            })
        })
        .collect()
}

fn print_errors(errors: &[normalizer::ConversionError]) {
    for e in errors {
        eprintln!("  Error: {} — {}", abbreviate_home_path(&e.path), e.error);
    }
}

/// A Name mode failure, reported like a failed item of a folder conversion.
fn single_error(path: &Path, e: normalizer::NormalizerError) -> normalizer::ConversionError {
    normalizer::ConversionError {
        path: path.to_path_buf(),
        error: e.without_path(),
    }
}

/// Text report of a conversion, or of a dry run in the same layout: what was (or
/// would be) converted, a count line, then the errors.
fn print_report(
    target: NormalizationTarget,
    done: &[String],
    errors: &[normalizer::ConversionError],
    dry_run: bool,
) {
    if done.is_empty() && errors.is_empty() {
        println!("Nothing to convert.");
        return;
    }
    if !done.is_empty() {
        if dry_run {
            println!("Would convert to {}:", target);
        } else {
            println!("Converted to {}:", target);
        }
        for p in done {
            println!("  {}", p);
        }
    }
    let verb = if dry_run {
        "would be converted"
    } else {
        "converted"
    };
    println!("{} {verb}, {}", done.len(), count(errors.len(), "error"));
    print_errors(errors);
}

/// Exit with an error (after the report is printed) when items could not be
/// converted, so scripts can tell.
fn conversion_result(errors: usize, dry_run: bool) -> Result<(), Box<dyn std::error::Error>> {
    if errors == 0 {
        return Ok(());
    }
    let verb = if dry_run { "cannot" } else { "could not" };
    Err(format!("{} {verb} be converted", count(errors, "item")).into())
}

// === Log ===

/// The period `log show` covers when none is given.
pub(crate) const DEFAULT_LAST: &str = "30m";

/// `log show --last`: what `log show --last` takes, a number with an optional unit
/// (`s`, `m`, `h`, `d`; seconds without one) or `boot`.
pub(crate) fn parse_last(s: &str) -> Result<String, String> {
    let digits = s.strip_suffix(['s', 'm', 'h', 'd']).unwrap_or(s);
    if s == "boot" || (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())) {
        Ok(s.to_string())
    } else {
        Err(
            "expected a number with an optional unit s, m, h or d (e.g. 30m, 2h), or 'boot'"
                .to_string(),
        )
    }
}

fn cmd_log(action: Option<LogAction>) -> Result<(), Box<dyn std::error::Error>> {
    let action = action.unwrap_or(LogAction::Show {
        last: DEFAULT_LAST.to_string(),
        json: false,
    });
    match action {
        LogAction::Show { last, json } => cmd_log_show(&last, json),
        LogAction::Stream { json } => cmd_log_stream(json),
    }
}

/// A log entry as JSON: the full timestamp (`2026-12-02 11:23:45.123456+0900`), the
/// level (`default`, `info`, `debug`, `error`, `fault`) and the message.
fn log_entry_json(e: &log_service::LogEntry) -> serde_json::Value {
    json!({
        "timestamp": e.full_timestamp,
        "level": e.level.to_lowercase(),
        "message": e.message,
    })
}

/// What `log show` prints when the period has no entries.
fn no_logs_message(last: &str) -> String {
    if last == "boot" {
        "No logs found since the last boot.".to_string()
    } else {
        format!("No logs found for the last {last}.")
    }
}

/// Prints `log show` entries as they are read: one line each, or one JSON array.
struct LogPrinter {
    json: bool,
    printed: usize,
}

impl LogPrinter {
    fn entry(&mut self, out: &mut impl Write, e: &log_service::LogEntry) -> std::io::Result<()> {
        if self.json {
            let separator = if self.printed == 0 { "[" } else { "," };
            write!(out, "{separator}{}", log_entry_json(e))?;
        } else {
            writeln!(out, "{} {}", e.display_time, e.message)?;
        }
        self.printed += 1;
        Ok(())
    }

    /// Closes the JSON array, or says that the period has no entries.
    fn finish(&self, out: &mut impl Write, last: &str) -> std::io::Result<()> {
        match (self.json, self.printed) {
            (true, 0) => writeln!(out, "[]")?,
            (true, _) => writeln!(out, "]")?,
            (false, 0) => writeln!(out, "{}", no_logs_message(last))?,
            (false, _) => {}
        }
        out.flush()
    }
}

fn cmd_log_show(last: &str, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    // Printed as `log` reads them: a long period can be hundreds of MB of its output.
    let mut out = std::io::stdout().lock();
    let mut printer = LogPrinter { json, printed: 0 };
    let mut write_error = None;
    let read = log_service::read_log_history(last, |entry| match printer.entry(&mut out, &entry) {
        Ok(()) => ControlFlow::Continue(()),
        Err(e) => {
            write_error = Some(e);
            ControlFlow::Break(())
        }
    });
    if let Some(e) = write_error {
        return Err(e.into());
    }
    // An error only when nothing was read; an opened JSON array is closed either way.
    if printer.printed == 0 {
        read.map_err(|e| format!("Failed to get logs: {e}"))?;
    }
    printer.finish(&mut out, last)?;
    Ok(())
}

fn cmd_log_stream(json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let (mut stream, entries) = log_service::LogStream::start(Stdio::inherit())?;
    for entry in entries {
        if json {
            println!("{}", log_entry_json(&entry));
        } else {
            println!("{} {}", entry.display_time, entry.message);
        }
    }
    // Ctrl+C ends this process too (the whole process group gets it), so getting here
    // means `log` ended by itself; its own message, if any, went to stderr.
    Err(stream.end_reason().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> StatusReport {
        StatusReport {
            watcher_running: true,
            waiting: None,
            stream_down: false,
            not_responding: false,
            binary: "/opt/homebrew/Cellar/nfd2nfc/3.0.0/bin/nfd2nfc".to_string(),
            watcher_binary: Some("/opt/homebrew/Cellar/nfd2nfc/3.0.0/bin/nfd2nfc-watcher".into()),
            watcher_binary_exists: true,
            mismatch_exe_dir: None,
            config_path: "~/.config/nfd2nfc/config.toml".to_string(),
            config_exists: true,
            config_applied: "yes",
            config_error: None,
            plist_path: "~/Library/LaunchAgents/x.plist".to_string(),
            plist_exists: true,
            summary: Some(ConfigSummary {
                paths: [4, 1, 0, 1, 0, 2],
                total: 8,
                protect_total: 16,
                protect_not_found: 0,
                protect_invalid: 0,
            }),
            fda: FdaStatus::Granted,
            update: Some(Update::UpToDate("3.0.0".to_string())),
        }
    }

    fn text(report: &StatusReport) -> (String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        report.write_text(&mut out, &mut err).unwrap();
        (
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn status_text() {
        let (out, err) = text(&report());
        let version = env!("CARGO_PKG_VERSION");
        assert_eq!(
            out,
            format!(
                "Watcher:          running
Version:          {version}
Binary:           /opt/homebrew/Cellar/nfd2nfc/3.0.0/bin/nfd2nfc
Watcher binary:   /opt/homebrew/Cellar/nfd2nfc/3.0.0/bin/nfd2nfc-watcher
Config:           ~/.config/nfd2nfc/config.toml
Config applied:   yes
Plist:            ~/Library/LaunchAgents/x.plist
Registered paths: 8 total (4 active, 1 redundant, 1 not found, 2 permission denied)
Protect patterns: 16
Full Disk Access: granted
Update:           up to date
"
            )
        );
        assert_eq!(err, "");
    }

    #[test]
    fn status_text_variants() {
        let mut r = report();
        r.stream_down = true;
        r.mismatch_exe_dir = Some("/usr/local/bin".to_string());
        r.config_exists = false;
        r.summary = Some(ConfigSummary {
            paths: [0; 6],
            total: 0,
            protect_total: 3,
            protect_not_found: 1,
            protect_invalid: 2,
        });
        r.update = Some(Update::Available("3.1.0".to_string()));
        let (out, err) = text(&r);
        assert!(out.starts_with(
            "Watcher:          running, not watching (event stream failed; retrying)\n"
        ));
        assert!(out.contains("\nConfig:           not created\n"), "{out}");
        assert!(out.contains("\nRegistered paths: 0 total\n"), "{out}");
        assert!(
            out.contains("\nProtect patterns: 3 (1 not found, 2 invalid)\n"),
            "{out}"
        );
        assert!(
            out.ends_with("\nUpdate:           v3.1.0 available\n"),
            "{out}"
        );
        assert_eq!(
            err,
            "  ⚠ Mismatch: this nfd2nfc is at /usr/local/bin, but the plist runs a different watcher.\n              Run 'nfd2nfc watcher restart' to update the plist.\n"
        );

        // Waiting wins over a stream that is down; a missing watcher shows no warning.
        r.waiting = Some(AccessWait::WatchFolders);
        r.watcher_binary_exists = false;
        r.update = None;
        let (out, err) = text(&r);
        assert!(out.starts_with("Watcher:          running, waiting to open the watch folders (macOS may be asking for permission)\n"), "{out}");
        assert!(
            out.contains("\nWatcher binary:   /opt/homebrew/Cellar/nfd2nfc/3.0.0/bin/nfd2nfc-watcher (not found)\n"),
            "{out}"
        );
        assert!(out.ends_with("\nUpdate:           unknown\n"), "{out}");
        assert_eq!(err, "");

        r.update = Some(Update::ComingToHomebrew("3.1.0".to_string()));
        let (out, _) = text(&r);
        assert!(
            out.ends_with("\nUpdate:           v3.1.0 released (Homebrew update in progress)\n"),
            "{out}"
        );

        // Not responding wins over any state line.
        r.not_responding = true;
        let (out, _) = text(&r);
        assert!(out.starts_with("Watcher:          running, not responding (no heartbeat for 5 s; 'nfd2nfc watcher restart' restarts it)\n"), "{out}");
        assert_eq!(r.to_json()["not_responding"], true);

        r.not_responding = false;
        r.watcher_running = false;
        r.waiting = None;
        r.watcher_binary = None;
        let (out, _) = text(&r);
        assert!(out.starts_with("Watcher:          stopped\n"), "{out}");
        assert!(out.contains("\nWatcher binary:   unknown (failed to parse plist)\n"));
        r.plist_exists = false;
        let (out, _) = text(&r);
        assert!(out.contains("\nWatcher binary:   not registered\n"));
        assert!(out.contains("\nPlist:            not created\n"));
    }

    #[test]
    fn status_json() {
        let v = report().to_json();
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "watcher",
                "waiting_to_open",
                "stream_down",
                "not_responding",
                "version",
                "binary",
                "watcher_binary",
                "config",
                "plist",
                "registered_paths",
                "protect_patterns",
                "full_disk_access",
                "update_status",
                "latest_version"
            ]
        );
        assert_eq!(
            v["registered_paths"].to_string(),
            r#"{"total":8,"active":4,"redundant":1,"duplicate":0,"not_found":1,"not_a_directory":0,"permission_denied":2}"#
        );
        assert_eq!(
            v["protect_patterns"],
            json!({"total": 16, "not_found": 0, "invalid": 0})
        );
        assert_eq!(v["watcher"], "running");
        assert!(v["waiting_to_open"].is_null());
        assert_eq!(v["update_status"], "up_to_date");
        assert_eq!(v["latest_version"], "3.0.0");
        let update = |update: Option<Update>| {
            let mut r = report();
            r.update = update;
            let v = r.to_json();
            (v["update_status"].clone(), v["latest_version"].clone())
        };
        let coming = Update::ComingToHomebrew("3.1.0".to_string());
        assert_eq!(
            update(Some(coming)),
            (json!("coming_to_homebrew"), json!("3.1.0"))
        );
        let available = Update::Available("3.1.0".to_string());
        assert_eq!(
            update(Some(available)),
            (json!("available"), json!("3.1.0"))
        );
        assert_eq!(update(None), (json!("unknown"), json!(null)));
        assert_eq!(
            v["config"],
            json!({"path": "~/.config/nfd2nfc/config.toml", "exists": true, "applied": "yes", "error": null})
        );
        assert_eq!(v["full_disk_access"], "granted");
    }

    /// Full Disk Access in snake_case in JSON (like every other value), words in text.
    #[test]
    fn status_full_disk_access() {
        let mut r = report();
        r.fda = FdaStatus::NotGranted;
        assert_eq!(r.to_json()["full_disk_access"], "not_granted");
        assert!(text(&r).0.contains("\nFull Disk Access: not granted\n"));
        r.fda = FdaStatus::Unknown;
        assert_eq!(r.to_json()["full_disk_access"], "unknown");
        assert!(text(&r).0.contains("\nFull Disk Access: unknown\n"));
    }

    /// A config file that cannot be read: said so, and no counts (not the defaults').
    #[test]
    fn status_with_an_unreadable_config() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("config.toml");
        fs::write(&file, "garbage = [").unwrap();
        let (_, err) = config::load_config_from(&file);
        let err = err.unwrap();
        let mut r = report();
        r.config_error = Some((
            err.user_message(),
            format!("{} ({})", err.user_message(), err),
        ));
        r.summary = None;

        let (out, _) = text(&r);
        assert!(out.contains("\nConfig:           ~/.config/nfd2nfc/config.toml (cannot be read: Config file format is invalid; see 'nfd2nfc config list')\n"), "{out}");
        assert!(out.contains("\nRegistered paths: unknown\n"), "{out}");
        assert!(out.contains("\nProtect patterns: unknown\n"), "{out}");

        let v = r.to_json();
        assert!(v["registered_paths"].is_null());
        assert!(v["protect_patterns"].is_null());
        let error = v["config"]["error"].as_str().unwrap();
        assert!(
            error.starts_with("Config file format is invalid (Parse error"),
            "{error}"
        );
    }

    #[test]
    fn config_summary_counts_by_status() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("config.toml");
        let watch = dir.path().join("w");
        fs::create_dir(&watch).unwrap();
        fs::write(
            &file,
            format!(
                "config_version = 3\nprotect_patterns = [\"*.app\", \"{0}/nope\"]\n\n\
                 [[paths]]\npath = \"{0}\"\naction = \"watch\"\n\n\
                 [[paths]]\npath = \"{0}/missing\"\naction = \"watch\"\n",
                watch.display()
            ),
        )
        .unwrap();
        let (config, err) = config::load_config_from(&file);
        assert!(err.is_none());
        let summary = ConfigSummary::of(&config);
        assert_eq!(summary.total, 2);
        assert_eq!(summary.paths, [1, 0, 0, 1, 0, 0]);
        assert_eq!(summary.paths_text(), "2 total (1 active, 1 not found)");
        assert_eq!(summary.protect_text(), "2 (1 not found)");
    }

    #[test]
    fn paths_are_normalized_lexically() {
        assert_eq!(
            normalize_lexically(Path::new("/nonexistent-nfd2nfc/a/b/.././c/")),
            Path::new("/nonexistent-nfd2nfc/a/c")
        );
        assert_eq!(normalize_lexically(Path::new("/..")), Path::new("/"));
        assert_eq!(
            normalize_lexically(Path::new("/a/../../b")),
            Path::new("/b")
        );

        // `..` after a symlink leads to the parent of the link's target: kept as is.
        let dir = tempfile::TempDir::new().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(root.join("real/inner")).unwrap();
        std::os::unix::fs::symlink(root.join("real/inner"), root.join("link")).unwrap();
        let through = root.join("link/../x");
        assert_eq!(normalize_lexically(&through), through);
        let below = root.join("link/inner2/..");
        assert_eq!(normalize_lexically(&below), below);
        assert_eq!(
            normalize_lexically(&root.join("real/inner/..")),
            root.join("real")
        );
    }

    #[test]
    fn config_applied_from_heartbeat() {
        let info = |hash: &str| HeartbeatInfo {
            version: "3.0.0".to_string(),
            config_hash: hash.to_string(),
            process: None,
            waiting: None,
            stream_down: false,
        };
        // No watcher (or an empty heartbeat): the file is not even read.
        assert_eq!(
            config_applied_status(None, || panic!("not needed")),
            "unknown"
        );
        assert_eq!(
            config_applied_status(Some(&info(CONFIG_HASH_INVALID)), || {
                CONFIG_HASH_INVALID.to_string()
            }),
            "no"
        );
        assert_eq!(
            config_applied_status(Some(&info("abc")), || "abc".to_string()),
            "yes"
        );
        assert_eq!(
            config_applied_status(Some(&info("abc")), || "def".to_string()),
            "no"
        );
    }

    #[test]
    fn lock_file_is_taken_in_turn() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("sub/x.lock");
        let first = lock_file_within(&path, std::time::Duration::ZERO);
        assert!(matches!(first, FileLock::Held(_)));
        let wait = std::time::Duration::from_millis(120);
        assert!(matches!(lock_file_within(&path, wait), FileLock::Busy));
        drop(first);
        assert!(matches!(lock_file_within(&path, wait), FileLock::Held(_)));
        assert!(matches!(
            lock_file_within(&dir.path().join("missing\0"), wait),
            FileLock::Unavailable
        ));
    }

    #[test]
    fn fda_status_from_launchctl_list() {
        let list = |body: &str| format!("{{\n\t\"Label\" = \"nfd2nfc-fda-check\";\n{body}}};\n");
        // Still running, or no result yet.
        assert_eq!(
            parse_fda_status(&list("\t\"PID\" = 123;\n\t\"LastExitStatus\" = 0;\n")),
            None
        );
        assert_eq!(parse_fda_status(&list("")), None);
        let status =
            |raw: &str| parse_fda_status(&list(&format!("\t\"LastExitStatus\" = {raw};\n")));
        assert_eq!(status("0"), Some(FdaStatus::Granted));
        assert_eq!(status("256"), Some(FdaStatus::NotGranted));
        assert_eq!(status("512"), Some(FdaStatus::Unknown));
        // Killed by a signal (SIGKILL, SIGSEGV): not a result.
        assert_eq!(status("9"), Some(FdaStatus::Unknown));
        assert_eq!(status("11"), Some(FdaStatus::Unknown));
        assert_eq!(status("x"), None);
    }

    #[test]
    fn convert_access_errors_name_the_path() {
        let gone = std::io::Error::from_raw_os_error(libc::ENOENT);
        assert_eq!(path_error("~/x", &gone), "Path does not exist: ~/x");
        let not_dir = std::io::Error::from_raw_os_error(libc::ENOTDIR);
        assert_eq!(path_error("~/x", &not_dir), "Path does not exist: ~/x");
        let denied = std::io::Error::from_raw_os_error(libc::EACCES);
        assert_eq!(
            path_error("~/x", &denied),
            "Cannot access ~/x: Permission denied (os error 13)"
        );
    }

    #[test]
    fn log_periods() {
        for ok in ["30m", "2h", "7d", "45s", "120", "boot"] {
            assert_eq!(parse_last(ok).as_deref(), Ok(ok));
        }
        for bad in ["", "m", "1x", "-5m", "1.5h", "30mm", "Boot", " 5m"] {
            assert!(parse_last(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn no_logs_messages() {
        assert_eq!(
            no_logs_message("boot"),
            "No logs found since the last boot."
        );
        assert_eq!(no_logs_message("30m"), "No logs found for the last 30m.");
    }

    #[test]
    fn protect_list_aligns_wide_patterns() {
        let nfd = NormalizationTarget::NFD.convert("한글*");
        let patterns = [
            ProtectPattern::new("한글*.txt"),
            ProtectPattern::new("*.app"),
            ProtectPattern::new(&nfd),
        ];
        let width = patterns.iter().map(|p| p.raw.width()).max().unwrap();
        assert_eq!(width, 9);
        let columns: Vec<usize> = patterns
            .iter()
            .map(|p| {
                let line = pattern_line(p, width);
                line[..line.find("  name").unwrap()].width()
            })
            .collect();
        assert_eq!(columns, [9, 9, 9]);
    }

    #[test]
    fn entry_numbers() {
        assert_eq!(parse_index("1"), Ok(1));
        assert_eq!(parse_index("12"), Ok(12));
        for bad in ["0", "-1", "x", ""] {
            assert!(parse_index(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn log_entries_as_json() {
        let entry = log_service::LogEntry {
            display_time: "12-02 11:23:45".to_string(),
            full_timestamp: "2026-12-02 11:23:45.123456+0900".to_string(),
            message: "NFD→NFC: ~/a".to_string(),
            level: "Default".to_string(),
        };
        assert_eq!(
            log_entry_json(&entry),
            json!({
                "timestamp": "2026-12-02 11:23:45.123456+0900",
                "level": "default",
                "message": "NFD→NFC: ~/a",
            })
        );
    }

    /// What `log show` prints for entries with these messages.
    fn printed_log(json: bool, messages: &[&str]) -> String {
        let mut out = Vec::new();
        let mut printer = LogPrinter { json, printed: 0 };
        for e in log_entries(messages) {
            printer.entry(&mut out, &e).unwrap();
        }
        printer.finish(&mut out, "30m").unwrap();
        String::from_utf8(out).unwrap()
    }

    fn log_entries(messages: &[&str]) -> Vec<log_service::LogEntry> {
        messages
            .iter()
            .map(|m| log_service::LogEntry {
                display_time: "12-02 11:23:45".to_string(),
                full_timestamp: "2026-12-02 11:23:45.123456+0900".to_string(),
                message: m.to_string(),
                level: "Default".to_string(),
            })
            .collect()
    }

    #[test]
    fn log_entries_as_text() {
        assert_eq!(printed_log(false, &[]), "No logs found for the last 30m.\n");
        assert_eq!(printed_log(false, &["a"]), "12-02 11:23:45 a\n");
        assert_eq!(
            printed_log(false, &["a", "b"]),
            "12-02 11:23:45 a\n12-02 11:23:45 b\n"
        );
    }

    /// One JSON array, as when all entries were printed at once.
    #[test]
    fn log_entries_as_one_json_array() {
        for messages in [&[][..], &["a"], &["a", "b \"q\""]] {
            let items: Vec<serde_json::Value> =
                log_entries(messages).iter().map(log_entry_json).collect();
            assert_eq!(printed_log(true, messages), format!("{}\n", json!(items)));
        }
        assert_eq!(printed_log(true, &[]), "[]\n");
    }
}
