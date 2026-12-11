mod cli;
mod daemon_controller;
mod log_service;
mod log_store;
mod tui;
mod version;

use clap::{Parser, Subcommand};
use std::path::PathBuf;

use cli::{ActionArg, ConvertMode, TargetArg};

#[derive(Parser)]
#[command(
    version,
    about = "NFD/NFC filename converter for macOS.\nRun without arguments to launch TUI."
)]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Show overall status (watcher, paths, FDA, update)
    Status {
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Control the watcher service
    Watcher {
        #[command(subcommand)]
        action: WatcherAction,
    },
    /// Manage watch paths and protect patterns
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Convert filenames between NFD and NFC
    Convert {
        /// Target file or directory path
        path: String,
        /// Conversion scope
        #[arg(long, value_enum, default_value_t = ConvertMode::Name, ignore_case = true)]
        mode: ConvertMode,
        /// Target form
        #[arg(long, value_enum, default_value_t = TargetArg::Nfc, ignore_case = true)]
        target: TargetArg,
        /// Also convert protected items, the target itself included (same as Protect: Off in the TUI)
        #[arg(long)]
        no_protect: bool,
        /// Preview changes without converting
        #[arg(long)]
        dry_run: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// View watcher logs (defaults to 'show --last 30m' if no subcommand)
    Log {
        #[command(subcommand)]
        action: Option<LogAction>,
    },
}

#[derive(Subcommand)]
enum LogAction {
    /// Show past logs for a time period (default if no subcommand)
    Show {
        /// Time range: a number with s, m, h or d (seconds if none; e.g. 5m, 1h), or
        /// "boot" (since the last boot)
        #[arg(long, default_value = cli::DEFAULT_LAST, value_parser = cli::parse_last)]
        last: String,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Stream live logs in real-time (Ctrl+C to stop)
    Stream {
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum WatcherAction {
    /// Start the watcher service
    Start,
    /// Stop the watcher service
    Stop,
    /// Restart the watcher service
    Restart,
}

#[derive(Subcommand)]
enum ConfigAction {
    /// List configured paths
    List {
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Add a path to watch or exclude
    Add {
        /// Target directory path
        path: String,
        /// What to do with the path
        #[arg(long, value_enum, default_value_t = ActionArg::Watch)]
        action: ActionArg,
        /// Preview the effect without saving
        #[arg(long)]
        dry_run: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Remove a path by index (1-based)
    Remove {
        /// The entry's number in 'nfd2nfc config list'
        #[arg(value_parser = cli::parse_index)]
        index: usize,
        /// Preview the effect without saving
        #[arg(long)]
        dry_run: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Manage protect patterns (items that are never renamed)
    Protect {
        #[command(subcommand)]
        action: ProtectAction,
    },
    /// Show what the watcher does with each path, and which rule decides it
    Check {
        /// Paths to check (they do not need to exist)
        #[arg(required = true)]
        paths: Vec<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum ProtectAction {
    /// List protect patterns
    List {
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Add a pattern: a name (e.g. "*.app", ".*") or a path (e.g. "~/Library")
    Add {
        pattern: String,
        /// Preview the effect without saving
        #[arg(long)]
        dry_run: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Remove a pattern
    Remove {
        pattern: String,
        /// Preview the effect without saving
        #[arg(long)]
        dry_run: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Replace all patterns with the defaults
    Reset {
        /// Preview the effect without saving
        #[arg(long)]
        dry_run: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();

    // Everything below uses the home folder (config, plist and heartbeat paths).
    // Without one, core would exit with 0 (right for the watcher under launchd).
    if let Err(msg) = require_home(nfd2nfc_core::constants::find_home_dir()) {
        eprintln!("Error: {msg}");
        std::process::exit(1);
    }

    // Rewrite a config file from an older version once, before any command reads it.
    let migration_note = match nfd2nfc_core::config::migrate_config() {
        Ok(Some(migration)) => Some((
            format!(
                "Migrated config from version {} to {} (backup: {})",
                migration.from,
                nfd2nfc_core::config::CURRENT_VERSION,
                nfd2nfc_core::utils::abbreviate_home_path(&migration.backup)
            ),
            false,
        )),
        Ok(None) => None,
        Err(e) => Some((format!("Failed to migrate config: {}", e), true)),
    };

    match args.command {
        None => tui::run(migration_note),
        Some(cmd) => {
            // End quietly when the output is closed (`| head`) instead of panicking
            // in println!.
            // SAFETY: restores the default action for SIGPIPE; no handler is involved.
            unsafe {
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            }
            if let Some((note, _)) = &migration_note {
                eprintln!("{}", note);
            }
            if let Err(e) = cli::run(cmd) {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            }
            Ok(())
        }
    }
}

/// Fails without a home folder.
fn require_home(home: Option<PathBuf>) -> Result<PathBuf, &'static str> {
    home.ok_or("cannot find the home folder (HOME is not set and the user database has none)")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_home_folder_is_required() {
        assert!(require_home(None).is_err());
        assert_eq!(require_home(Some("/x".into())), Ok(PathBuf::from("/x")));
    }

    #[test]
    fn arguments_are_consistent() {
        use clap::CommandFactory;
        Args::command().debug_assert();
    }
}
