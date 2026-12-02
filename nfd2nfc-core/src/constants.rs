use std::time::Duration;

use crate::utils::expand_tilde;
use std::path::PathBuf;
use std::process;
use std::sync::LazyLock;

pub const NFD2NFC_SERVICE_LABEL: &str = "io.github.elgar328.nfd2nfc";

/// Base heartbeat interval in milliseconds. All other heartbeat timing constants are derived from this.
const HEARTBEAT_BASE_MS: u64 = 500;

/// How often the watcher writes the heartbeat file.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(HEARTBEAT_BASE_MS);
/// Maximum age of the heartbeat file before the watcher is considered dead (1.5x base interval).
pub const HEARTBEAT_MAX_AGE: Duration = Duration::from_millis(HEARTBEAT_BASE_MS * 3 / 2);
/// How often the TUI checks the heartbeat file (same as base interval).
pub const HEARTBEAT_CHECK_INTERVAL: Duration = Duration::from_millis(HEARTBEAT_BASE_MS);

pub static CONFIG_PATH: LazyLock<PathBuf> =
    LazyLock::new(|| expand_tilde("~/.config/nfd2nfc/config.toml"));

pub static HEARTBEAT_PATH: LazyLock<PathBuf> = LazyLock::new(|| {
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("nfd2nfc")
        .join("heartbeat")
});

/// Present while a watcher runs; one left behind at start means the last run ended
/// without a clean stop.
pub static RUNNING_MARKER_PATH: LazyLock<PathBuf> =
    LazyLock::new(|| HEARTBEAT_PATH.with_file_name("running"));

/// Times (unix seconds) of recent runs that ended without a clean stop. The watcher
/// stops being started again after a few in a short time; starting it on purpose
/// clears the list.
pub static UNCLEAN_EXITS_PATH: LazyLock<PathBuf> =
    LazyLock::new(|| HEARTBEAT_PATH.with_file_name("unclean-exits"));

pub static HOME_DIR: LazyLock<PathBuf> = LazyLock::new(|| match dirs::home_dir() {
    Some(path) => path,
    None => {
        eprintln!("HOME environment variable is not set.");
        // Exit normally to prevent auto-restart.
        process::exit(0);
    }
});

/// Plist path for the current service label.
pub static PLIST_PATH: LazyLock<PathBuf> = LazyLock::new(|| {
    HOME_DIR
        .join("Library/LaunchAgents")
        .join(format!("{}.plist", NFD2NFC_SERVICE_LABEL))
});

/// Legacy plist path for migration from Homebrew-managed service.
pub static LEGACY_PLIST_PATH: LazyLock<PathBuf> = LazyLock::new(|| {
    HOME_DIR
        .join("Library/LaunchAgents")
        .join("homebrew.mxcl.nfd2nfc.plist")
});
