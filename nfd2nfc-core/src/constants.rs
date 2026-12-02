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

/// `~/Library/Caches/nfd2nfc/heartbeat`. Its folder also holds the watcher's other
/// state (`running`, `unclean-exits`, `resume-state`, `startup-scan`) and the CLI's
/// `fda-check.lock`. Built on [`HOME_DIR`] like the plist path: without a home folder
/// the process exits (see there) rather than using a shared folder such as `/tmp`.
pub static HEARTBEAT_PATH: LazyLock<PathBuf> =
    LazyLock::new(|| HOME_DIR.join("Library/Caches/nfd2nfc/heartbeat"));

/// Present while a watcher runs; one left behind at start means the last run ended
/// without a clean stop.
pub static RUNNING_MARKER_PATH: LazyLock<PathBuf> =
    LazyLock::new(|| HEARTBEAT_PATH.with_file_name("running"));

/// Times (unix seconds) of the last runs that ended without a clean stop (at most
/// 10). After three within ten minutes the watcher exits with 0 at start, so launchd
/// does not start it again. Cleared after five minutes of running and whenever
/// nfd2nfc (re)starts the service.
pub static UNCLEAN_EXITS_PATH: LazyLock<PathBuf> =
    LazyLock::new(|| HEARTBEAT_PATH.with_file_name("unclean-exits"));

/// The user's home folder: `$HOME`, else the user database. `None` if neither has
/// one.
pub fn find_home_dir() -> Option<PathBuf> {
    dirs::home_dir()
}

/// The home folder. Without one the process exits here with 0: the watcher relies on
/// this (launchd does not start it again after exit 0). nfd2nfc checks
/// [`find_home_dir`] first and exits with an error instead.
pub static HOME_DIR: LazyLock<PathBuf> = LazyLock::new(|| match find_home_dir() {
    Some(path) => path,
    None => {
        eprintln!("No home folder: HOME is not set and the user database has none.");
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
