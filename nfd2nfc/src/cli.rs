use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};

use serde_json::json;

use nfd2nfc_core::config::{self, Config, PathAction, PathEntry, PathStatus};
use nfd2nfc_core::constants::{CONFIG_PATH, PLIST_PATH};
use nfd2nfc_core::normalizer::{self, NormalizationTarget, get_actual_file_name};
use nfd2nfc_core::protect::{PatternStatus, ProtectPattern, ProtectRules, validate_pattern};
use nfd2nfc_core::utils::{
    AccessWait, CONFIG_HASH_INVALID, abbreviate_home_path, count, current_config_hash, expand_tilde,
};

use crate::daemon_controller;
use crate::log_service;
use crate::version;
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
        } => cmd_convert(&path, &mode, &target, no_protect, dry_run, json),
        Command::Log { action } => cmd_log(action),
    }
}

// === Status ===

fn cmd_status(json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let watcher_running = daemon_controller::check_watcher_status();
    // A watch folder it is waiting to open (macOS may be asking for access).
    let waiting = watcher_running
        .then(daemon_controller::watcher_waiting)
        .flatten();
    // Running without an event stream (it retries): nothing is watched.
    let stream_down =
        watcher_running && waiting.is_none() && daemon_controller::watcher_stream_down();
    let version = env!("CARGO_PKG_VERSION");
    let binary = std::env::current_exe()
        .ok()
        .and_then(|p| fs::canonicalize(&p).ok().or(Some(p)))
        .map(|p| abbreviate_home_path(&p))
        .unwrap_or_else(|| "unknown".to_string());

    // Watcher binary from plist
    let (watcher_binary_display, watcher_binary_raw, watcher_binary_exists) =
        get_watcher_binary_from_plist();

    // Config & Plist existence
    let config_path = abbreviate_home_path(&CONFIG_PATH);
    let config_exists = CONFIG_PATH.exists();
    let plist_path = abbreviate_home_path(&PLIST_PATH);
    let plist_exists = PLIST_PATH.exists();

    // Registered paths
    let (config, _) = config::load_config();
    let mut active = 0u32;
    let mut redundant = 0u32;
    let mut duplicate = 0u32;
    let mut not_found = 0u32;
    let mut not_a_directory = 0u32;
    let mut permission_denied = 0u32;
    for entry in &config.paths {
        match entry.status {
            PathStatus::Active => active += 1,
            PathStatus::Redundant(_) => redundant += 1,
            PathStatus::Duplicate(_) => duplicate += 1,
            PathStatus::NotFound => not_found += 1,
            PathStatus::NotADirectory => not_a_directory += 1,
            PathStatus::PermissionDenied => permission_denied += 1,
        }
    }
    let total = config.paths.len() as u32;

    // Protect patterns
    let protect_total = config.protect.len() as u32;
    let protect_not_found = config
        .protect
        .iter()
        .filter(|p| p.status == PatternStatus::NotFound)
        .count() as u32;
    let protect_invalid = config
        .protect
        .iter()
        .filter(|p| matches!(p.status, PatternStatus::Invalid(_)))
        .count() as u32;

    // FDA check (use raw path for spawning)
    let fda = check_fda_via_watcher(&watcher_binary_raw);

    let config_applied = config_applied_status(watcher_running);

    // Update check (with timeout)
    let update_status = check_update_status_with_timeout();

    if json {
        let (update_status_str, latest_version) = match &update_status {
            UpdateStatus::Available(ver) => ("available", Some(ver.as_str())),
            UpdateStatus::UpToDate(ver) => ("up_to_date", Some(ver.as_str())),
            UpdateStatus::Unknown => ("unknown", None),
        };

        let output = json!({
            "watcher": if watcher_running { "running" } else { "stopped" },
            "waiting_to_open": waiting.as_ref().map(|w| json!({
                "path": match w {
                    AccessWait::Folder(path) => Some(abbreviate_home_path(path)),
                    AccessWait::WatchFolders => None,
                },
            })),
            "stream_down": stream_down,
            "version": version,
            "binary": binary,
            "watcher_binary": {
                "path": watcher_binary_display,
                "exists": watcher_binary_exists,
            },
            "config": {
                "path": config_path,
                "exists": config_exists,
                "applied": config_applied,
            },
            "plist": {
                "path": plist_path,
                "exists": plist_exists,
            },
            "registered_paths": {
                "total": total,
                "active": active,
                "redundant": redundant,
                "duplicate": duplicate,
                "not_found": not_found,
                "not_a_directory": not_a_directory,
                "permission_denied": permission_denied,
            },
            "protect_patterns": {
                "total": protect_total,
                "not_found": protect_not_found,
                "invalid": protect_invalid,
            },
            "full_disk_access": fda,
            "update_status": update_status_str,
            "latest_version": latest_version,
        });
        println!("{}", output);
    } else {
        match (&waiting, watcher_running) {
            (Some(wait), _) => println!(
                "Watcher:          running, waiting to open {} (macOS may be asking for permission)",
                daemon_controller::wait_target(wait)
            ),
            (None, true) if stream_down => {
                println!("Watcher:          running, not watching (event stream failed; retrying)")
            }
            (None, true) => println!("Watcher:          running"),
            (None, false) => println!("Watcher:          stopped"),
        }
        println!("Version:          {}", version);
        println!("Binary:           {}", binary);

        // Watcher binary
        match &watcher_binary_display {
            Some(p) if watcher_binary_exists => {
                println!("Watcher binary:   {}", p);
                // Check mismatch with sibling (both canonicalized)
                if let Ok(sibling) = daemon_controller::watcher_binary_path() {
                    let sibling_canonical =
                        fs::canonicalize(&sibling).unwrap_or_else(|_| sibling.clone());
                    let plist_canonical = watcher_binary_raw
                        .as_ref()
                        .and_then(|r| fs::canonicalize(r).ok());
                    if let Some(plist_c) = plist_canonical
                        && sibling_canonical != plist_c
                    {
                        let exe_dir = std::env::current_exe()
                            .ok()
                            .and_then(|e| e.parent().map(|p| p.display().to_string()))
                            .unwrap_or_default();
                        eprintln!(
                            "  ⚠ Mismatch: current nfd2nfc is at {}, but plist points elsewhere.",
                            exe_dir
                        );
                        eprintln!("              Run 'nfd2nfc watcher restart' to update plist.");
                    }
                }
            }
            Some(_) => println!("Watcher binary:   not found"),
            None => {
                if plist_exists {
                    println!("Watcher binary:   unknown (failed to parse plist)");
                } else {
                    println!("Watcher binary:   not registered");
                }
            }
        }

        // Config
        if config_exists {
            println!("Config:           {}", config_path);
        } else {
            println!("Config:           not created");
        }
        println!("Config applied:   {}", config_applied);

        // Plist
        if plist_exists {
            println!("Plist:            {}", plist_path);
        } else {
            println!("Plist:            not created");
        }

        // Registered paths
        if total == 0 {
            println!("Registered paths: 0 total");
        } else {
            let mut parts = Vec::new();
            if active > 0 {
                parts.push(format!("{} active", active));
            }
            if redundant > 0 {
                parts.push(format!("{} redundant", redundant));
            }
            if duplicate > 0 {
                parts.push(format!("{} duplicate", duplicate));
            }
            if not_found > 0 {
                parts.push(format!("{} not found", not_found));
            }
            if not_a_directory > 0 {
                parts.push(format!("{} not a directory", not_a_directory));
            }
            if permission_denied > 0 {
                parts.push(format!("{} permission denied", permission_denied));
            }
            println!("Registered paths: {} total ({})", total, parts.join(", "));
        }

        // Protect patterns
        let mut protect_parts = Vec::new();
        if protect_not_found > 0 {
            protect_parts.push(format!("{} not found", protect_not_found));
        }
        if protect_invalid > 0 {
            protect_parts.push(format!("{} invalid", protect_invalid));
        }
        if protect_parts.is_empty() {
            println!("Protect patterns: {}", protect_total);
        } else {
            println!(
                "Protect patterns: {} ({})",
                protect_total,
                protect_parts.join(", ")
            );
        }

        // FDA
        println!("Full Disk Access: {}", fda);

        // Update
        match &update_status {
            UpdateStatus::Available(ver) => println!("Update:           v{} available", ver),
            UpdateStatus::UpToDate(_) => println!("Update:           up to date"),
            UpdateStatus::Unknown => println!("Update:           unknown"),
        }
    }

    Ok(())
}

/// Whether the running watcher has applied the config file as it is now:
/// `yes`, `no` (not read yet, or kept the previous config because the file is
/// invalid), or `unknown` (watcher stopped, or a build that does not report it).
fn config_applied_status(watcher_running: bool) -> &'static str {
    if !watcher_running {
        return "unknown";
    }
    match daemon_controller::read_heartbeat_info() {
        // An unreadable file hashes like an invalid one, but the watcher did not apply it.
        Some(info) if info.config_hash == CONFIG_HASH_INVALID => "no",
        Some(info) if info.config_hash == current_config_hash(&CONFIG_PATH) => "yes",
        Some(_) => "no",
        None => "unknown",
    }
}

enum UpdateStatus {
    Available(String),
    UpToDate(String),
    Unknown,
}

fn check_update_status_with_timeout() -> UpdateStatus {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(version::latest_release());
    });
    match rx.recv_timeout(std::time::Duration::from_secs(5)) {
        Ok(Some(latest)) if version::is_newer_than_current(&latest) => {
            UpdateStatus::Available(latest)
        }
        Ok(Some(latest)) => UpdateStatus::UpToDate(latest),
        // The check failed or took too long.
        Ok(None) | Err(_) => UpdateStatus::Unknown,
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
        .unwrap_or_else(|_| raw_path.clone());
    (Some(display_path), Some(raw_path), exists)
}

/// launchd label of the one-off FDA check job.
const FDA_CHECK_LABEL: &str = "nfd2nfc-fda-check";

/// Remove the FDA check job from launchd (errors ignored: it may not exist).
fn remove_fda_job() {
    let _ = ProcessCommand::new("launchctl")
        .args(["remove", FDA_CHECK_LABEL])
        .stderr(Stdio::null())
        .stdout(Stdio::null())
        .status();
}

/// Check FDA by running the watcher binary with --check-fda, submitted through
/// launchctl so that it does not inherit the terminal's TCC permissions.
fn check_fda_via_watcher(watcher_path: &Option<String>) -> &'static str {
    let path = match watcher_path {
        Some(p) if Path::new(p).exists() => p,
        _ => return "unknown",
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
        _ => return "unknown",
    }

    // Poll for completion (max 1 second, 50ms intervals)
    let result = poll_fda_result();
    remove_fda_job();
    result
}

/// Poll `launchctl list` for the FDA check job's result (see `parse_fda_status`).
fn poll_fda_result() -> &'static str {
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

    "unknown"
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
fn parse_fda_status(list: &str) -> Option<&'static str> {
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
        "unknown"
    } else {
        match raw >> 8 {
            0 => "granted",
            1 => "not granted",
            _ => "unknown",
        }
    })
}

// === Watcher ===

/// Prepare the plist and start the watcher. Preparing it already loads the service
/// when there was no plist (or only the legacy one); then only the start is confirmed.
fn start_watcher() -> Result<(), String> {
    let loaded = daemon_controller::ensure_plist_up_to_date()
        .map_err(|e| format!("Failed to prepare plist: {}", e))?;
    if loaded {
        daemon_controller::confirm_watcher_started()
    } else {
        daemon_controller::try_start_watcher()
    }
    .map_err(|e| format!("Failed to start watcher: {}", e))
}

fn cmd_watcher(action: WatcherAction) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        WatcherAction::Start => {
            if daemon_controller::check_watcher_status() {
                println!("Watcher is already running.");
                return Ok(());
            }
            start_watcher()?;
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
            if !daemon_controller::check_watcher_status() {
                start_watcher()?;
                println!("Watcher started.");
                return Ok(());
            }
            // Updating the plist may already reload the watcher; then only the
            // start is confirmed.
            let loaded = daemon_controller::ensure_plist_up_to_date()
                .map_err(|e| format!("Failed to prepare plist: {}", e))?;
            if loaded {
                daemon_controller::confirm_watcher_started()
            } else {
                daemon_controller::try_restart_watcher()
            }
            .map_err(|e| format!("Failed to restart watcher: {}", e))?;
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
        } => cmd_config_add(&path, &action, dry_run, json),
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
            .is_some_and(|n| !nfd2nfc_core::is_nfc(n));
        let decision = explain(&path, &config, nearest_device(&path));
        if json {
            let (kind, entry, pattern) = match &decision {
                Decision::Convert { entry } => ("convert", Some(*entry), None),
                Decision::Protected { entry, pattern } => {
                    ("protected", Some(*entry), Some(pattern.clone()))
                }
                Decision::Excluded { entry } => ("excluded", Some(*entry), None),
                Decision::ContainsWatchPath { entry } => {
                    ("contains_watch_path", Some(*entry), None)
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
                        "watched, name is already NFC ({})",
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
                Decision::ContainsWatchPath { entry } => format!(
                    "not renamed: it is or contains a configured path ({})",
                    entry_label(&config, *entry)
                ),
                Decision::OtherVolume { entry } => format!(
                    "not converted: on another volume than {}; add that volume's folder as its own entry to convert it",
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

fn path_status_note(entry: &PathEntry, paths: &[PathEntry]) -> Option<String> {
    match &entry.status {
        PathStatus::Active => entry.other_volume_in.map(|idx| {
            format!(
                "on another volume inside #{}: {}",
                idx + 1,
                abbreviate_path_str(&paths[idx].raw)
            )
        }),
        PathStatus::Redundant(idx) => Some(format!(
            "covered by #{}: {}",
            idx + 1,
            abbreviate_path_str(&paths[*idx].raw)
        )),
        PathStatus::Duplicate(idx) => Some(format!(
            "same path as #{}: {}",
            idx + 1,
            abbreviate_path_str(&paths[*idx].raw)
        )),
        PathStatus::NotFound => Some("path does not exist".to_string()),
        PathStatus::NotADirectory => Some("path is not a directory".to_string()),
        PathStatus::PermissionDenied => Some("permission denied".to_string()),
    }
}

fn abbreviate_path_str(path: &str) -> String {
    abbreviate_home_path(Path::new(path))
}

fn entry_to_json(index: usize, entry: &PathEntry, paths: &[PathEntry]) -> serde_json::Value {
    let note = path_status_note(entry, paths);
    json!({
        "index": index + 1,
        "path": abbreviate_path_str(&entry.raw),
        "action": entry.action.config_str(),
        "status": path_status_to_str(&entry.status),
        "note": note,
    })
}

/// A status with index references replaced by the referenced entry's path,
/// so statuses can be compared between lists whose order differs.
#[derive(PartialEq)]
enum StatusKey {
    Plain(PathStatus),
    Redundant(String),
    Duplicate(String),
}

fn status_key(status: &PathStatus, paths: &[PathEntry]) -> StatusKey {
    match status {
        PathStatus::Redundant(i) => StatusKey::Redundant(paths[*i].raw.clone()),
        PathStatus::Duplicate(i) => StatusKey::Duplicate(paths[*i].raw.clone()),
        s => StatusKey::Plain(*s),
    }
}

fn snapshot_statuses(paths: &[PathEntry]) -> Vec<(String, StatusKey)> {
    paths
        .iter()
        .map(|e| (e.raw.clone(), status_key(&e.status, paths)))
        .collect()
}

/// Indices (in `after`) of entries whose status changed compared to `before`.
/// `skip` excludes a newly added entry.
fn affected_indices(
    before: &[(String, StatusKey)],
    after: &[PathEntry],
    skip: Option<usize>,
) -> Vec<usize> {
    let mut used = vec![false; before.len()];
    let mut affected = Vec::new();
    for (i, entry) in after.iter().enumerate() {
        if Some(i) == skip {
            continue;
        }
        let Some(j) = (0..before.len()).find(|&j| !used[j] && before[j].0 == entry.raw) else {
            continue;
        };
        used[j] = true;
        if before[j].1 != status_key(&entry.status, after) {
            affected.push(i);
        }
    }
    affected
}

fn affected_entries_json(affected: &[usize], paths: &[PathEntry]) -> Vec<serde_json::Value> {
    affected
        .iter()
        .map(|&i| entry_to_json(i, &paths[i], paths))
        .collect()
}

fn print_affected_entries(affected: &[usize], paths: &[PathEntry]) {
    if affected.is_empty() {
        println!("  No existing entries affected.");
    } else {
        println!("  Affected entries:");
        for &i in affected {
            let e = &paths[i];
            let n = path_status_note(e, paths);
            println!(
                "    #{}: {} → {}{}",
                i + 1,
                abbreviate_path_str(&e.raw),
                path_status_to_str(&e.status),
                match &n {
                    Some(n) => format!(" ({})", n),
                    None => String::new(),
                },
            );
        }
    }
}

fn cmd_config_list(json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let config = load_config_for_read();

    if json {
        let entries: Vec<serde_json::Value> = config
            .paths
            .iter()
            .enumerate()
            .map(|(i, entry)| entry_to_json(i, entry, &config.paths))
            .collect();
        println!("{}", json!(entries));
    } else {
        if config.paths.is_empty() {
            println!("No paths configured.");
            return Ok(());
        }
        for (i, entry) in config.paths.iter().enumerate() {
            let note = path_status_note(entry, &config.paths);
            let note_str = match &note {
                Some(n) => format!("  ({})", n),
                None => String::new(),
            };
            println!(
                "#{:<3} {}  {}  {}{}",
                i + 1,
                abbreviate_path_str(&entry.raw),
                entry.action.config_str(),
                path_status_to_str(&entry.status),
                note_str,
            );
        }
    }

    Ok(())
}

fn parse_action(s: &str) -> Result<PathAction, String> {
    PathAction::from_config_str(s).ok_or_else(|| {
        format!(
            "Invalid action '{}'. Use 'watch', 'watch_top_level', or 'exclude'.",
            s
        )
    })
}

fn cmd_config_add(
    path: &str,
    action: &str,
    dry_run: bool,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let action_val = parse_action(action)?;
    let mut config = load_config_for_edit()?;

    if path.is_empty() {
        return Err("The path is empty".into());
    }
    // Relative paths are taken from the current directory here; the config keeps
    // absolute paths only.
    let expanded = std::path::absolute(expand_tilde(path))?;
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
    config.paths.push(PathEntry::new(expanded, action_val));
    config.refresh_statuses();

    // Paths are kept sorted, so look the new entry up again.
    let new_idx = config
        .paths
        .iter()
        .position(|e| e.raw == raw)
        .unwrap_or(config.paths.len() - 1);
    let new_entry = &config.paths[new_idx];

    if dry_run {
        let affected = affected_indices(&before, &config.paths, Some(new_idx));

        if json {
            let added_json = entry_to_json(new_idx, new_entry, &config.paths);
            let affected_json = affected_entries_json(&affected, &config.paths);
            println!(
                "{}",
                json!({"would_add": added_json, "affected": affected_json})
            );
        } else {
            let note = path_status_note(new_entry, &config.paths);
            println!(
                "[dry-run] Would add: {} ({})",
                abbreviate_path_str(&raw),
                action_val.config_str(),
            );
            println!(
                "  → Status: {}{}",
                path_status_to_str(&new_entry.status),
                match &note {
                    Some(n) => format!(" ({})", n),
                    None => String::new(),
                },
            );
            print_affected_entries(&affected, &config.paths);
        }
    } else {
        config.save_to_file(&CONFIG_PATH)?;

        if json {
            println!(
                "{}",
                json!({"added": entry_to_json(new_idx, new_entry, &config.paths)})
            );
        } else {
            println!(
                "Added: {} ({})",
                abbreviate_path_str(&raw),
                action_val.config_str(),
            );
        }
    }

    Ok(())
}

fn cmd_config_remove(
    index: usize,
    dry_run: bool,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if index == 0 {
        return Err("Index must be 1 or greater.".into());
    }

    let mut config = load_config_for_edit()?;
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
    let removed_json = entry_to_json(idx, &config.paths[idx], &config.paths);
    let removed = config.paths.remove(idx);
    config.refresh_statuses();

    if dry_run {
        let affected = affected_indices(&before, &config.paths, None);

        if json {
            let affected_json = affected_entries_json(&affected, &config.paths);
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
            print_affected_entries(&affected, &config.paths);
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
    p.kind.map(|k| k.as_str()).unwrap_or("-")
}

fn pattern_to_json(p: &ProtectPattern) -> serde_json::Value {
    json!({
        "pattern": p.raw,
        "type": p.kind.map(|k| k.as_str()),
        "status": pattern_status_to_str(&p.status),
        "note": pattern_note(p),
    })
}

fn print_pattern(p: &ProtectPattern, width: usize) {
    let note = match pattern_note(p) {
        Some(n) => format!("  ({})", n),
        None => String::new(),
    };
    println!(
        "{:<width$}  {:<4}  {}{}",
        p.raw,
        pattern_kind_str(p),
        pattern_status_to_str(&p.status),
        note,
        width = width
    );
}

fn print_patterns(patterns: &[ProtectPattern]) {
    let width = patterns
        .iter()
        .map(|p| p.raw.chars().count())
        .max()
        .unwrap_or(0);
    for p in patterns {
        print_pattern(p, width);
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
    validate_pattern(pattern)
        .map_err(|e| format!("Invalid pattern '{}': {}", pattern.trim(), e))?;
    let mut config = load_config_for_edit()?;
    if let Some(i) = config.find_pattern(pattern, None) {
        return Err(format!("Pattern already exists: {}", config.protect[i].raw).into());
    }

    config.protect.push(ProtectPattern::new(pattern));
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

enum ConvertMode {
    Name,
    TopLevel,
    Recursive,
}

fn parse_convert_mode(s: &str) -> Result<ConvertMode, String> {
    match s.to_lowercase().as_str() {
        "name" => Ok(ConvertMode::Name),
        "top_level" => Ok(ConvertMode::TopLevel),
        "recursive" => Ok(ConvertMode::Recursive),
        _ => Err(format!(
            "Invalid mode '{}'. Use 'name', 'top_level', or 'recursive'.",
            s
        )),
    }
}

fn parse_target(s: &str) -> Result<NormalizationTarget, String> {
    match s.to_lowercase().as_str() {
        "nfc" => Ok(NormalizationTarget::NFC),
        "nfd" => Ok(NormalizationTarget::NFD),
        _ => Err(format!("Invalid target '{}'. Use 'nfc' or 'nfd'.", s)),
    }
}

fn cmd_convert(
    path: &str,
    mode: &str,
    target: &str,
    no_protect: bool,
    dry_run: bool,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mode_val = parse_convert_mode(mode)?;
    let target_val = parse_target(target)?;
    let expanded = expand_tilde(path);

    // Name mode renames a symlink itself, so a link to a missing item counts too;
    // folder modes work on what the path leads to.
    let found = match mode_val {
        ConvertMode::Name => fs::symlink_metadata(&expanded).is_ok(),
        ConvertMode::TopLevel | ConvertMode::Recursive => expanded.exists(),
    };
    if !found {
        return Err(format!("Path does not exist: {}", path).into());
    }
    if !matches!(mode_val, ConvertMode::Name) && !expanded.is_dir() {
        return Err(
            format!("Not a directory: {path}; use --mode name to convert its own name").into(),
        );
    }

    // Folder conversions apply protect patterns below the (canonical) target folder.
    let (path_val, rules) = match mode_val {
        ConvertMode::Name => (expanded, ProtectRules::empty()),
        ConvertMode::TopLevel | ConvertMode::Recursive => {
            let rules = if no_protect {
                ProtectRules::empty()
            } else {
                load_config_for_read().protect_rules()
            };
            (fs::canonicalize(&expanded)?, rules)
        }
    };

    if dry_run {
        cmd_convert_dry_run(&path_val, mode_val, target_val, &rules, json)
    } else {
        cmd_convert_execute(&path_val, mode_val, target_val, &rules, json)
    }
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
        println!("No files need conversion.");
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

fn cmd_convert_dry_run(
    path: &Path,
    mode: ConvertMode,
    target: NormalizationTarget,
    rules: &ProtectRules,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Folder modes walk exactly as the conversion does, without renaming.
    let (would_convert, errors, skipped, not_downloaded) = match mode {
        ConvertMode::Name => {
            let (would_convert, errors) = match normalizer::preview_single_file(path, target) {
                Ok(Some(_)) => (vec![abbreviate_home_path(path)], Vec::new()),
                Ok(None) => (Vec::new(), Vec::new()),
                Err(e) => (Vec::new(), vec![single_error(path, e)]),
            };
            (would_convert, errors, Vec::new(), Vec::new())
        }
        ConvertMode::TopLevel | ConvertMode::Recursive => {
            let recursive = matches!(mode, ConvertMode::Recursive);
            let result = normalizer::normalize_directory(path, recursive, target, rules, true)?;
            let would_convert = result
                .converted
                .iter()
                .map(|r| abbreviate_home_path(&r.from))
                .collect();
            (
                would_convert,
                result.errors,
                display_paths(&result.skipped),
                display_paths(&result.not_downloaded),
            )
        }
    };

    if json {
        println!(
            "{}",
            json!({
                "target": target.to_string().to_lowercase(),
                "would_convert": would_convert,
                "count": would_convert.len(),
                "errors": json_errors(&errors),
                "skipped": skipped,
                "not_downloaded": not_downloaded,
            })
        );
    } else {
        print_report(target, &would_convert, &errors, true);
        print_skipped(&skipped, &not_downloaded);
    }

    conversion_result(errors.len(), true)
}

fn cmd_convert_execute(
    path: &Path,
    mode: ConvertMode,
    target: NormalizationTarget,
    rules: &ProtectRules,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    match mode {
        ConvertMode::Name => {
            let (result, errors) = match normalizer::normalize_single_file(path, target) {
                Ok(result) => (result, Vec::new()),
                Err(e) => (None, vec![single_error(path, e)]),
            };
            let converted: Vec<String> =
                result.iter().map(|r| abbreviate_home_path(&r.to)).collect();
            if json {
                println!(
                    "{}",
                    json!({
                        "target": target.to_string().to_lowercase(),
                        "converted": converted,
                        "errors": json_errors(&errors),
                        "count": converted.len(),
                        "skipped": [],
                        "not_downloaded": [],
                    })
                );
            } else {
                print_report(target, &converted, &errors, false);
            }
            conversion_result(errors.len(), false)?;
        }
        ConvertMode::TopLevel | ConvertMode::Recursive => {
            let recursive = matches!(mode, ConvertMode::Recursive);
            let result = normalizer::normalize_directory(path, recursive, target, rules, false)?;
            let skipped = display_paths(&result.skipped);
            let not_downloaded = display_paths(&result.not_downloaded);
            let converted: Vec<String> = result
                .converted
                .iter()
                .map(|r| abbreviate_home_path(&r.to))
                .collect();

            if json {
                println!(
                    "{}",
                    json!({
                        "target": target.to_string().to_lowercase(),
                        "converted": converted,
                        "errors": json_errors(&result.errors),
                        "count": result.converted.len(),
                        "skipped": skipped,
                        "not_downloaded": not_downloaded,
                    })
                );
            } else {
                print_report(target, &converted, &result.errors, false);
                print_skipped(&skipped, &not_downloaded);
            }
            conversion_result(result.errors.len(), false)?;
        }
    }

    Ok(())
}

// === Log ===

/// The period `log show` covers when none is given.
pub(crate) const DEFAULT_LAST: &str = "30m";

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

fn cmd_log_show(last: &str, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let entries =
        log_service::get_log_history(last).map_err(|e| format!("Failed to get logs: {}", e))?;

    if json {
        let items: Vec<serde_json::Value> = entries.iter().map(log_entry_json).collect();
        println!("{}", json!(items));
    } else if entries.is_empty() {
        println!("No logs found for the last {}.", last);
    } else {
        for entry in &entries {
            println!("{} {}", entry.display_time, entry.message);
        }
    }

    Ok(())
}

fn cmd_log_stream(json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let (_stream, entries) = log_service::LogStream::start()?;
    for entry in entries {
        if json {
            println!("{}", log_entry_json(&entry));
        } else {
            println!("{} {}", entry.display_time, entry.message);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(status("0"), Some("granted"));
        assert_eq!(status("256"), Some("not granted"));
        assert_eq!(status("512"), Some("unknown"));
        // Killed by a signal (SIGKILL, SIGSEGV): not a result.
        assert_eq!(status("9"), Some("unknown"));
        assert_eq!(status("11"), Some("unknown"));
        assert_eq!(status("x"), None);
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
}
