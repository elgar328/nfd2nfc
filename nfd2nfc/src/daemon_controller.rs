use nfd2nfc_core::constants::{
    HEARTBEAT_MAX_AGE, HEARTBEAT_PATH, LEGACY_PLIST_PATH, NFD2NFC_SERVICE_LABEL, PLIST_PATH,
    UNCLEAN_EXITS_PATH,
};
use nfd2nfc_core::utils::{
    AccessWait, HeartbeatInfo, abbreviate_home_path, plist_program_path, xml_escape,
};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

static GUI_DOMAIN: LazyLock<String> = LazyLock::new(|| {
    // SAFETY: getuid() is always safe and never fails.
    let uid = unsafe { libc::getuid() };
    format!("gui/{uid}")
});

/// How long to wait for launchd to remove a service after `bootout`. A stopping
/// watcher may finish pending work for up to 3 s, and launchd kills it after its
/// exit timeout (5 s).
const BOOTOUT_WAIT: Duration = Duration::from_secs(10);
const BOOTOUT_POLL: Duration = Duration::from_millis(50);

fn service_target(label: &str) -> String {
    format!("{}/{label}", *GUI_DOMAIN)
}

/// Ask launchd to stop and remove a service. Returns immediately, while the process
/// may still be stopping; the returned text is bootout's error output, if any.
fn send_bootout(target: &str) -> String {
    Command::new("launchctl")
        .args(["bootout", target])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string())
        .unwrap_or_default()
}

/// Whether launchd still has the service (also while it is stopping). Any failure
/// to tell counts as gone, so callers go on as they would without waiting.
fn service_loaded(target: &str) -> bool {
    Command::new("launchctl")
        .args(["print", target])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Call `loaded` until it returns false or `timeout` has passed. True once it is gone.
fn wait_until_gone(mut loaded: impl FnMut() -> bool, timeout: Duration, step: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !loaded() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(step);
    }
}

/// Wait until launchd has removed the service after `send_bootout`: loading it again
/// before then fails ("Bootstrap failed: 5").
fn wait_for_removal(target: &str, bootout_err: &str) -> Result<(), String> {
    if wait_until_gone(|| service_loaded(target), BOOTOUT_WAIT, BOOTOUT_POLL) {
        return Ok(());
    }
    let mut msg = format!(
        "The watcher service did not stop within {} s",
        BOOTOUT_WAIT.as_secs()
    );
    if !bootout_err.is_empty() {
        msg.push_str(&format!(" ({bootout_err})"));
    }
    Err(msg)
}

/// Stop and remove a service from launchd by label, and wait until it is gone.
fn bootout_service(label: &str) -> Result<(), String> {
    let target = service_target(label);
    let err = send_bootout(&target);
    wait_for_removal(&target, &err)
}

/// Load a service plist into launchd.
fn bootstrap_service(action_desc: &str) -> Result<(), String> {
    let output = Command::new("launchctl")
        .args(["bootstrap", &*GUI_DOMAIN])
        .arg(&*PLIST_PATH)
        .output()
        .map_err(|e| format!("Failed to {action_desc}: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("Failed to {action_desc}: {stderr}"));
    }
    Ok(())
}

/// Enable or disable the service for auto-start on login (ignores errors).
fn set_service_enabled(enabled: bool) {
    let subcmd = if enabled { "enable" } else { "disable" };
    let target = service_target(NFD2NFC_SERVICE_LABEL);
    let _ = Command::new("launchctl").args([subcmd, &target]).output();
}

/// Clean stale registration, enable, and bootstrap the service. The old watcher is
/// gone after the bootout; its heartbeat file is removed so that only the new
/// watcher's heartbeat confirms the start. Every load (a start, a restart, a reload of
/// a changed plist, the legacy migration) also clears the record of failed runs, so a
/// watcher that stopped after repeated failures can start again.
fn load_service(action_desc: &str) -> Result<(), String> {
    bootout_service(NFD2NFC_SERVICE_LABEL)?;
    let _ = std::fs::remove_file(&*HEARTBEAT_PATH);
    let _ = std::fs::remove_file(&*UNCLEAN_EXITS_PATH);
    set_service_enabled(true);
    bootstrap_service(action_desc)
}

fn launch_watcher_and_confirm() -> Result<(), String> {
    load_service("start watcher")?;
    confirm_watcher_started()
}

/// Wait until a watcher that was just loaded writes its heartbeat (max 5 seconds).
pub fn confirm_watcher_started() -> Result<(), String> {
    for _ in 0..250 {
        std::thread::sleep(Duration::from_millis(20));
        if check_heartbeat_fresh(HEARTBEAT_MAX_AGE) {
            return Ok(());
        }
    }

    Err("The watcher service was loaded, but no heartbeat was detected".to_string())
}

/// Stop the service and disable auto-start, then wait until it has stopped. Auto-start
/// is disabled before the wait, so quitting during it cannot leave it enabled.
fn unload_watcher_service() -> Result<(), String> {
    let target = service_target(NFD2NFC_SERVICE_LABEL);
    let err = send_bootout(&target);
    set_service_enabled(false);
    wait_for_removal(&target, &err)
}

/// Read what the running watcher reports in its heartbeat file. `None` for watchers
/// that write an empty heartbeat (before automatic config reload existed). Call only
/// while a watcher runs: it waits a moment when there is no heartbeat file.
pub fn read_heartbeat_info() -> Option<HeartbeatInfo> {
    let read = || std::fs::read_to_string(&*HEARTBEAT_PATH).ok();
    // The watcher replaces the file atomically; retry once in case it was mid-write
    // by an older build that truncated it first.
    let text = match read() {
        Some(t) if !t.is_empty() => t,
        _ => {
            std::thread::sleep(Duration::from_millis(20));
            read()?
        }
    };
    HeartbeatInfo::parse(&text)
}

/// Whether the heartbeat file comes from a watcher of an older build, one that does
/// not apply config changes by itself (an empty file, or one without a config hash).
/// No file is not such a watcher: none runs, or one is stopping or starting.
pub fn heartbeat_lacks_config_hash() -> bool {
    lacks_config_hash(std::fs::read_to_string(&*HEARTBEAT_PATH).ok().as_deref())
}

fn lacks_config_hash(heartbeat: Option<&str>) -> bool {
    heartbeat.is_some_and(|text| HeartbeatInfo::parse(text).is_none())
}

/// How a wait is shown: the folder, or "the watch folders" when not known which.
pub fn wait_target(wait: &AccessWait) -> String {
    match wait {
        AccessWait::Folder(path) => abbreviate_home_path(path),
        AccessWait::WatchFolders => "the watch folders".to_string(),
    }
}

/// Check if heartbeat file exists and was modified within max_age.
fn check_heartbeat_fresh(max_age: Duration) -> bool {
    std::fs::metadata(&*HEARTBEAT_PATH)
        .and_then(|m| m.modified())
        .map(|t| t.elapsed().is_ok_and(|e| e < max_age))
        .unwrap_or(false)
}

/// Check if plist file exists.
fn is_plist_installed() -> bool {
    PLIST_PATH.exists()
}

/// File name of the watcher binary, next to `nfd2nfc`.
const WATCHER_NAME: &str = "nfd2nfc-watcher";

/// The watcher binary for the plist: a sibling of the current executable, by the
/// Homebrew `opt` path when this is a Homebrew install.
pub(crate) fn watcher_binary_path() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("Failed to get current exe: {e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "Failed to get exe parent directory".to_string())?;
    let watcher = dir.join(WATCHER_NAME);
    if !watcher.exists() {
        return Err(format!("Watcher binary not found: {}", watcher.display()));
    }
    Ok(homebrew_opt_path(&exe).unwrap_or(watcher))
}

/// For a Homebrew install (`<exe>` resolving to `.../Cellar/<name>/<version>/bin/`),
/// the watcher by the formula's `opt` link, which leads to the installed version.
/// `brew upgrade` keeps that link while it installs the new version (it removes only
/// the `bin` links first) and then points it at the new one, so the watcher sees a
/// replaced binary and restarts on it. `None` unless the link leads to the same file
/// as the sibling watcher.
fn homebrew_opt_path(exe: &Path) -> Option<PathBuf> {
    let real = std::fs::canonicalize(exe).ok()?;
    let bin = real.parent()?;
    let rack = bin.parent()?.parent()?;
    let cellar = rack.parent()?;
    if bin.file_name()? != "bin" || cellar.file_name()? != "Cellar" {
        return None;
    }
    let name = rack.file_name()?;
    let watcher = std::fs::canonicalize(bin.join(WATCHER_NAME)).ok()?;
    // The prefix the command was run from (`<prefix>/bin/nfd2nfc`), then the one
    // holding the Cellar (they differ when the Cellar is in the Homebrew repository).
    [exe.parent().and_then(Path::parent), cellar.parent()]
        .into_iter()
        .flatten()
        .map(|prefix| prefix.join("opt").join(name).join("bin").join(WATCHER_NAME))
        .find(|candidate| std::fs::canonicalize(candidate).is_ok_and(|c| c == watcher))
}

/// The watcher binary the installed plist runs.
pub(crate) fn plist_watcher_path() -> Option<String> {
    plist_program_path(&std::fs::read_to_string(&*PLIST_PATH).ok()?)
}

/// The launchd plist for the watcher service.
fn plist_content() -> Result<String, String> {
    Ok(plist_for(&watcher_binary_path()?))
}

/// The plist that runs `watcher`. launchd starts the watcher again after a crash or
/// an exit with an error, never after a normal exit (a stop, or a removed binary).
fn plist_for(watcher: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN"
  "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{watcher}</string>
    </array>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
        <key>Crashed</key>
        <true/>
    </dict>
    <key>RunAtLoad</key>
    <true/>
</dict>
</plist>
"#,
        label = NFD2NFC_SERVICE_LABEL,
        watcher = xml_escape(&watcher.display().to_string()),
    )
}

/// Generate the launchd plist file for the watcher service.
fn generate_plist() -> Result<(), String> {
    write_plist(&plist_content()?)
}

fn write_plist(plist_content: &str) -> Result<(), String> {
    // Ensure LaunchAgents directory exists.
    if let Some(parent) = PLIST_PATH.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create LaunchAgents directory: {e}"))?;
    }

    // Atomically: launchd (at login) or `plist_watcher_path` never reads a partial file.
    nfd2nfc_core::config::write_file_atomic(&PLIST_PATH, plist_content)
        .map_err(|e| format!("Failed to write plist: {e}"))?;

    Ok(())
}

/// Label of the legacy Homebrew service (`brew services`).
const LEGACY_LABEL: &str = "homebrew.mxcl.nfd2nfc";

/// What `ensure_plist_up_to_date` did.
pub struct PlistUpdate {
    /// It loaded the service: a caller about to start the watcher only has to confirm
    /// the start (loading it again would stop the one starting).
    pub loaded: bool,
    /// For the user to fix: a legacy plist that could not be removed.
    pub warning: Option<String>,
}

/// Migrate from the legacy Homebrew service (`brew services`) to the self-managed one:
/// the legacy service is booted out and its plist removed. The new service is loaded
/// only by a first migration (no new plist yet) or while the legacy service is loaded
/// (a watcher runs under the old label, so it keeps running under the new one). A
/// legacy plist left over by a migration that could not remove it therefore does not
/// start a watcher the user stopped. Returns whether it loaded the service, and a
/// warning when the legacy plist cannot be removed.
fn migrate_legacy_plist() -> Result<(bool, Option<String>), String> {
    if !LEGACY_PLIST_PATH.exists() {
        return Ok((false, None));
    }
    // Taken before the new plist is written below.
    let load = migration_loads(
        is_plist_installed(),
        service_loaded(&service_target(LEGACY_LABEL)),
    );

    if load {
        // The new plist (another file) first: if there is no watcher binary to run or
        // the plist cannot be written, the legacy service is left as it is rather than
        // removed with nothing to replace it.
        write_plist(&plist_content()?)?;
    }

    // Unload the legacy service (ignore errors — it may not be loaded).
    let _ = bootout_service(LEGACY_LABEL);

    // Delete the legacy plist file. Failing is only a warning: as an error it would
    // keep the user out of the TUI and of `watcher start`/`restart`.
    let warning = legacy_removal_warning(std::fs::remove_file(&*LEGACY_PLIST_PATH));

    if load {
        load_service("load migrated service")?;
    }

    Ok((load, warning))
}

/// Whether the legacy migration loads the new service: when there was no new plist
/// (a first migration) or the legacy service is loaded (a watcher runs under it).
fn migration_loads(new_plist_exists: bool, legacy_loaded: bool) -> bool {
    !new_plist_exists || legacy_loaded
}

/// The warning for a legacy plist that could not be removed (one already gone is fine).
fn legacy_removal_warning(removed: std::io::Result<()>) -> Option<String> {
    match removed {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Some(format!(
            "Could not remove the old Homebrew service file {} ({e}). Remove it, or macOS starts a second watcher at login",
            abbreviate_home_path(&LEGACY_PLIST_PATH)
        )),
        _ => None,
    }
}

/// Whether `ensure_plist_up_to_date` reloads the service (TUI start, CLI `watcher
/// start`/`restart`): only a running watcher, and only if its plist changed or it is
/// another version (one from before watchers restarted themselves on a replaced
/// binary). A stopped watcher stays stopped.
fn reload_needed(plist_changed: bool, running: bool, running_version: Option<&str>) -> bool {
    running && (plist_changed || running_version != Some(env!("CARGO_PKG_VERSION")))
}

/// Ensure the plist is installed and up to date.
/// - Legacy plist exists: migrate to the new label (see `migrate_legacy_plist`); unless
///   that loaded the service, go on as below
/// - Plist exists: rewrite it if it differs, and reload a running watcher if needed
///   (see `reload_needed`)
/// - Plist missing: generate and load (first install)
///
/// Returns whether it loaded the service, so a caller about to start the watcher only
/// has to confirm the start, and a warning for the user (a legacy plist that could
/// not be removed).
pub fn ensure_plist_up_to_date() -> Result<PlistUpdate, String> {
    let (migrated, warning) = migrate_legacy_plist()?;
    // A migration that did not load the service (a legacy plist left over, no watcher
    // under the old label) still goes on: the new plist may be outdated, or a running
    // watcher of another version may need a reload. The warning is kept either way.
    let loaded = migrated || update_plist()?;
    Ok(PlistUpdate { loaded, warning })
}

/// The part of `ensure_plist_up_to_date` after the legacy migration. Returns whether
/// it loaded the service.
fn update_plist() -> Result<bool, String> {
    if is_plist_installed() {
        // Without a watcher binary there is nothing better to write: keep the plist.
        let Ok(content) = plist_content() else {
            return Ok(false);
        };
        let changed = std::fs::read_to_string(&*PLIST_PATH).ok().as_deref() != Some(&content);
        if changed {
            write_plist(&content)?;
        }
        let running = check_watcher_status();
        // Only a running watcher's version matters (`read_heartbeat_info` waits a
        // moment when there is no heartbeat file).
        let running_version = running
            .then(read_heartbeat_info)
            .flatten()
            .map(|info| info.version);
        if reload_needed(changed, running, running_version.as_deref()) {
            // `load_service` removes the running service itself. Not stopped with
            // `unload_watcher_service` first: that disables auto-start, and quitting
            // during its wait would leave the watcher stopped and disabled.
            load_service("reload updated service")?;
            return Ok(true);
        }
        return Ok(false);
    }

    // Plist missing — first install, generate and start.
    generate_plist()?;
    load_service("start service")?;

    Ok(true)
}

/// Check if the watcher is running by verifying heartbeat file mtime is recent.
pub fn check_watcher_status() -> bool {
    check_heartbeat_fresh(HEARTBEAT_MAX_AGE)
}

/// Whether there is a watcher to stop or restart: one that writes its heartbeat, or a
/// service launchd still has (a watcher that stalled, keeps crashing, or exited).
pub fn watcher_present() -> bool {
    check_watcher_status() || service_loaded(&service_target(NFD2NFC_SERVICE_LABEL))
}

// Watcher control for the TUI and CLI (errors as text)

pub fn try_start_watcher() -> Result<(), String> {
    if check_watcher_status() {
        return Err("Watcher service is already running".to_string());
    }

    if !is_plist_installed() {
        generate_plist()?;
    }

    launch_watcher_and_confirm()
}

/// Stop the watcher and disable auto-start; an error if there is no watcher to stop
/// (see `watcher_present`).
pub fn try_stop_watcher() -> Result<(), String> {
    if !watcher_present() {
        return Err("Watcher service is not running".to_string());
    }
    stop_watcher()
}

/// Stop the watcher and disable auto-start, for a caller that has checked
/// `watcher_present` itself.
pub fn stop_watcher() -> Result<(), String> {
    unload_watcher_service()?;
    let _ = std::fs::remove_file(&*HEARTBEAT_PATH);
    Ok(())
}

/// Load the service again. Not stopped first with `unload_watcher_service`: that
/// disables auto-start, and quitting during its wait would leave the watcher stopped
/// and disabled; `load_service` removes the running service itself.
pub fn try_restart_watcher() -> Result<(), String> {
    if !watcher_present() {
        return Err("Watcher service is not running".to_string());
    }

    if !is_plist_installed() {
        generate_plist()?;
    }
    launch_watcher_and_confirm()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn the_legacy_migration_loads_only_first_or_for_a_loaded_legacy_service() {
        // No new plist yet: a first migration.
        assert!(migration_loads(false, false));
        assert!(migration_loads(false, true));
        // A legacy plist left over: the watcher is left as it is...
        assert!(!migration_loads(true, false));
        // ...unless one runs under the old label.
        assert!(migration_loads(true, true));
    }

    #[test]
    fn a_legacy_plist_that_cannot_be_removed_is_a_warning() {
        use std::io::{Error, ErrorKind};
        assert!(legacy_removal_warning(Ok(())).is_none());
        assert!(legacy_removal_warning(Err(Error::from(ErrorKind::NotFound))).is_none());
        let warning =
            legacy_removal_warning(Err(Error::from_raw_os_error(libc::EPERM))).expect("a warning");
        assert!(warning.contains("homebrew.mxcl.nfd2nfc.plist"), "{warning}");
    }

    #[test]
    fn only_a_heartbeat_without_config_hash_lacks_it() {
        assert!(!lacks_config_hash(None));
        assert!(lacks_config_hash(Some("")));
        assert!(!lacks_config_hash(Some("3.0.0\nabc\n")));
    }

    #[test]
    fn plist_restarts_only_after_a_failure() {
        let plist = plist_for(Path::new("/opt/a&b/nfd2nfc-watcher"));
        let keep_alive = &plist[plist.find("<key>KeepAlive</key>").unwrap()..];
        let keep_alive = &keep_alive[..keep_alive.find("</dict>").unwrap()];
        assert!(keep_alive.contains("<key>SuccessfulExit</key>\n        <false/>"));
        assert!(keep_alive.contains("<key>Crashed</key>\n        <true/>"));
        assert_eq!(
            plist_program_path(&plist).as_deref(),
            Some("/opt/a&b/nfd2nfc-watcher")
        );
    }

    #[test]
    fn waits_until_the_service_is_gone() {
        let step = Duration::from_millis(1);
        // Already gone: no wait.
        assert!(wait_until_gone(|| false, Duration::ZERO, step));
        // Gone after a few checks.
        let mut left = 3;
        assert!(wait_until_gone(
            || {
                left -= 1;
                left > 0
            },
            Duration::from_secs(5),
            step
        ));
        assert_eq!(left, 0);
        // Never gone: gives up at the deadline.
        assert!(!wait_until_gone(|| true, Duration::from_millis(20), step));
    }

    #[test]
    fn running_watcher_is_reloaded_only_when_needed() {
        let this = env!("CARGO_PKG_VERSION");
        // A stopped watcher stays stopped, also when its plist changed.
        assert!(!reload_needed(true, false, None));
        assert!(!reload_needed(false, false, Some("0.0.1")));
        assert!(reload_needed(true, true, Some(this)));
        // The same version restarts itself on a replaced binary.
        assert!(!reload_needed(false, true, Some(this)));
        assert!(reload_needed(false, true, Some("0.0.1")));
        assert!(reload_needed(false, true, None));
    }

    /// A Homebrew layout: `<prefix>/Cellar/nfd2nfc/<version>/bin`, with the `opt` and
    /// `bin` links pointing at `linked`.
    fn homebrew(prefix: &Path, versions: &[&str], linked: &str) {
        for v in versions {
            let bin = prefix.join("Cellar/nfd2nfc").join(v).join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::write(bin.join("nfd2nfc"), "").unwrap();
            std::fs::write(bin.join(WATCHER_NAME), "").unwrap();
        }
        std::fs::create_dir_all(prefix.join("opt")).unwrap();
        symlink(
            Path::new("../Cellar/nfd2nfc").join(linked),
            prefix.join("opt/nfd2nfc"),
        )
        .unwrap();
        std::fs::create_dir_all(prefix.join("bin")).unwrap();
        for name in ["nfd2nfc", WATCHER_NAME] {
            symlink(
                Path::new("../Cellar/nfd2nfc")
                    .join(linked)
                    .join("bin")
                    .join(name),
                prefix.join("bin").join(name),
            )
            .unwrap();
        }
    }

    #[test]
    fn homebrew_installs_use_the_opt_link() {
        let tmp = tempfile::TempDir::new().unwrap();
        // Canonical, so `/var` and `/private/var` do not differ.
        let prefix = std::fs::canonicalize(tmp.path()).unwrap();
        homebrew(&prefix, &["1.0"], "1.0");
        let opt = prefix.join("opt/nfd2nfc/bin").join(WATCHER_NAME);
        assert_eq!(
            homebrew_opt_path(&prefix.join("bin/nfd2nfc")),
            Some(opt.clone())
        );
        assert_eq!(
            homebrew_opt_path(&prefix.join("Cellar/nfd2nfc/1.0/bin/nfd2nfc")),
            Some(opt.clone())
        );
        assert_eq!(
            homebrew_opt_path(&prefix.join("opt/nfd2nfc/bin/nfd2nfc")),
            Some(opt)
        );
    }

    #[test]
    fn opt_link_to_another_version_is_not_used() {
        let tmp = tempfile::TempDir::new().unwrap();
        let prefix = std::fs::canonicalize(tmp.path()).unwrap();
        homebrew(&prefix, &["1.0", "2.0"], "2.0");
        assert_eq!(
            homebrew_opt_path(&prefix.join("Cellar/nfd2nfc/1.0/bin/nfd2nfc")),
            None
        );
    }

    #[test]
    fn other_installs_use_the_sibling() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = std::fs::canonicalize(tmp.path())
            .unwrap()
            .join("target/release");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("nfd2nfc"), "").unwrap();
        std::fs::write(dir.join(WATCHER_NAME), "").unwrap();
        assert_eq!(homebrew_opt_path(&dir.join("nfd2nfc")), None);
        assert_eq!(homebrew_opt_path(&dir.join("missing")), None);
    }
}
