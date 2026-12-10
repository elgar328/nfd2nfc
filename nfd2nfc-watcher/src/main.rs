mod exe;
mod fsevents;
mod handler;
mod resume;
mod scanner;
mod watcher;
use log::{debug, error, warn};
use nfd2nfc_core::config;
use nfd2nfc_core::constants::{CONFIG_PATH, HEARTBEAT_PATH, HOME_DIR, find_home_dir};
use nfd2nfc_core::logger::init_logger;
use std::any::Any;
use std::path::PathBuf;
use std::sync::LazyLock;

/// Exit codes of the watcher service. The launchd plist restarts it after a nonzero
/// exit (or a crash) and never after exit 0.
pub(crate) mod exit_code {
    /// Stopped on purpose (stop request, binary removed): not started again.
    pub const STOP: i32 = 0;
    /// A task or thread the watcher cannot run without failed, or the async runtime
    /// could not be built: started again.
    pub const FATAL: i32 = 70;
    /// The new binary could not be started yet: started again.
    pub const RETRY_LATER: i32 = 75;
}

/// Worker threads of the tokio runtime. The event loop future runs on the main thread
/// (`block_on`), but the workers drive its timers and signals and run the conversion
/// tasks; none of them blocks a worker (file system calls go to the blocking pool, see
/// `off_workers`; the heartbeat and binary watchdog loops each run on a blocking thread
/// of their own). Two, so a worker held up for a moment never stops the other.
const WORKER_THREADS: usize = 2;

fn build_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(WORKER_THREADS)
        .enable_all()
        .build()
}

/// Everything up to the event loop runs without the runtime, which is built only for
/// the service (not for `--version` and the other early flags).
fn main() {
    if std::env::args().any(|a| a == "--version" || a == "-V") {
        println!("nfd2nfc-watcher {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    if std::env::args().any(|a| a == "--check-fda") {
        std::process::exit(check_fda());
    }

    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--scan-benchmark") {
        let background = args.iter().any(|a| a == "--background");
        std::process::exit(scan_benchmark(args.get(i + 1), background));
    }

    // Identify this build before anything else (the binary may be replaced later).
    exe::init();
    resume::init_build_id();

    let verbose = 3;
    init_logger(verbose);
    install_panic_hook();

    // Without a home folder (see `HOME_DIR`) this exits with 0, so launchd does not
    // start the watcher again.
    LazyLock::force(&HOME_DIR);

    // The cache folder holds the heartbeat and the restart budget's files.
    if let Some(parent) = HEARTBEAT_PATH.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        warn!("Failed to create heartbeat directory: {}", e);
    }
    // As early as possible, so a failure in anything after counts (see `restarts`).
    // Stops here after repeated failures.
    watcher::restarts::check_at_start();

    // Looking at a cloud placeholder must never download it.
    scanner::set_process_io_policy();

    // Load the configuration file. On error, use empty config (no watch paths);
    // the file is checked again whenever it changes. Its stamp is taken first, so a
    // change made while it is read is noticed.
    let stamp = watcher::config_stamp();
    let loaded = watcher::load_config_file(&CONFIG_PATH);
    if let Some(e) = &loaded.error {
        warn!("Config load issue: {}", e);
    }

    // After the restart budget check, so a runtime that cannot be built counts as a
    // failed start; before the heartbeat, so it leaves none behind. (A worker thread
    // that cannot be started panics in `build` instead: exit 101 by the panic hook.)
    let runtime = match build_runtime() {
        Ok(runtime) => runtime,
        Err(e) => {
            error!("Cannot start the async runtime ({e}).");
            std::process::exit(exit_code::FATAL);
        }
    };

    if let Err(e) = watcher::write_heartbeat(&watcher::heartbeat_text(&loaded.hash, None, false)) {
        warn!("Failed to write initial heartbeat file: {}", e);
    }
    debug!("Heartbeat file initialized: {}", HEARTBEAT_PATH.display());

    // Never returns: the watcher ends by `process::exit` or `exec`.
    runtime.block_on(watcher::start_watcher(loaded, stamp));
}

/// Log every panic (stderr is not kept by launchd). A panic on the main thread (the
/// event loop) ends the process at once with 101: unwinding out of the runtime would
/// wait for blocking tasks that may never finish (a folder waiting for access). Other
/// threads unwind as usual (scan threads catch it, tasks mark their work unfinished).
fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("unnamed");
        let location = info
            .location()
            .map(|l| l.to_string())
            .unwrap_or_else(|| "unknown location".to_string());
        log::error!(
            "Panic in thread '{}' at {}: {}",
            name,
            location,
            panic_text(info.payload())
        );
        default(info);
        if name == "main" {
            std::process::exit(101);
        }
    }));
}

/// The message of a panic payload.
fn panic_text(payload: &(dyn Any + Send)) -> &str {
    if let Some(s) = payload.downcast_ref::<&str>() {
        s
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s
    } else {
        "(no message)"
    }
}

/// Development aid: walk `dir` like a startup scan without renaming anything and
/// print how long it took and how much CPU it used.
fn scan_benchmark(dir: Option<&String>, background: bool) -> i32 {
    use nfd2nfc_core::config::{ActiveEntry, PathAction};
    use nfd2nfc_core::scan::{NoControl, RulesCell, ScanOptions, ScanRules, run};

    let Some(dir) = dir.map(|d| nfd2nfc_core::utils::expand_tilde(d)) else {
        eprintln!("Usage: nfd2nfc-watcher --scan-benchmark <DIR> [--background]");
        return 2;
    };
    let dir = match std::fs::canonicalize(&dir) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{}: {}", dir.display(), e);
            return 2;
        }
    };
    if background {
        scanner::set_scan_thread_policies(true);
    }
    let (config, _) = config::load_config();
    let dev = match std::fs::metadata(&dir) {
        Ok(m) => std::os::unix::fs::MetadataExt::dev(&m),
        Err(e) => {
            eprintln!("{}: {}", dir.display(), e);
            return 2;
        }
    };
    let entry = ActiveEntry {
        canonical: dir.clone(),
        action: PathAction::Watch,
        dev,
    };
    let cell = RulesCell::new(ScanRules::from_parts(vec![entry], config.protect_rules()));

    let cpu_before = cpu_time();
    let started = std::time::Instant::now();
    let (mut dirs, mut entries, mut nfd, mut errors) = (0u64, 0u64, 0u64, 0u64);
    let mut queue = vec![nfd2nfc_core::scan::ScanJob::Tree(dir.clone())];
    while let Some(job) = queue.pop() {
        let r = run(job, &cell, ScanOptions { dry_run: true }, &NoControl);
        dirs += r.stats.dirs;
        entries += r.stats.entries;
        nfd += r.stats.converted;
        errors += r.stats.errors;
        queue.extend(r.follow_ups);
    }
    let wall = started.elapsed();
    let (user, sys) = cpu_time();
    println!("Scanned {} (dry run)", dir.display());
    println!("  folders: {dirs}, items: {entries}, NFD names: {nfd}, errors: {errors}");
    println!(
        "  wall: {:.2}s, cpu: user {:.2}s + sys {:.2}s{}",
        wall.as_secs_f64(),
        user - cpu_before.0,
        sys - cpu_before.1,
        if background { " (background QoS)" } else { "" }
    );
    0
}

/// User and system CPU seconds used by this process so far.
fn cpu_time() -> (f64, f64) {
    // SAFETY: rusage is a plain C struct filled by the call.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: valid pointer for the call.
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    let secs = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    (secs(usage.ru_utime), secs(usage.ru_stime))
}

/// Check Full Disk Access by attempting to access FDA-protected paths.
/// Uses approach from inket/FullDiskAccess (macOS 12+) with multiple fallbacks.
/// Returns exit code: 0 = granted, 1 = not granted, 2 = unknown.
fn check_fda() -> i32 {
    // Not `HOME_DIR`: without a home folder that exits with 0 without printing a verdict.
    let Some(home) = find_home_dir() else {
        println!("unknown");
        return 2;
    };

    // FDA-protected paths to try in order.
    let dir_paths = [
        home.join("Library/Containers/com.apple.stocks"), // macOS 12+
    ];
    let file_paths = [
        home.join("Library/Safari/CloudTabs.db"),
        home.join("Library/Messages/chat.db"),
        home.join("Library/Suggestions/snippets.db"),
    ];
    let (verdict, code) = fda_verdict(&dir_paths, &file_paths);
    println!("{}", verdict);
    code
}

/// The verdict for these probe paths, with its exit code. If any is accessible →
/// granted. If any is denied → not granted. If none gives an answer (missing, or
/// another error) → unknown.
fn fda_verdict(dir_paths: &[PathBuf], file_paths: &[PathBuf]) -> (&'static str, i32) {
    let judge = |result: std::io::Result<()>| match result {
        Ok(()) => Some(("granted", 0)),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Some(("not_granted", 1)),
        Err(_) => None,
    };
    // Read directly: checking first whether the folder exists would take a denied
    // folder for a missing one.
    let dirs = dir_paths.iter().map(|p| std::fs::read_dir(p).map(|_| ()));
    let files = file_paths
        .iter()
        .map(|p| std::fs::File::open(p).map(|_| ()));
    dirs.chain(files).find_map(judge).unwrap_or(("unknown", 2))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_runtime_has_its_few_workers() {
        let runtime = build_runtime().unwrap();
        assert_eq!(runtime.metrics().num_workers(), WORKER_THREADS);
    }

    #[test]
    fn fda_probe_reports_a_denied_folder() {
        use std::os::unix::fs::PermissionsExt;
        // Permission bits do not deny root anything.
        // SAFETY: plain call without arguments.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let temp = tempfile::TempDir::new().unwrap();
        let containers = temp.path().join("Containers");
        let stocks = containers.join("stocks");
        std::fs::create_dir_all(&stocks).unwrap();
        let missing = vec![temp.path().join("missing")];
        assert_eq!(fda_verdict(&missing, &missing), ("unknown", 2));
        assert_eq!(
            fda_verdict(std::slice::from_ref(&stocks), &missing),
            ("granted", 0)
        );
        // Its folder cannot be searched: a look at whether it exists says no.
        let mode = |m| std::fs::Permissions::from_mode(m);
        std::fs::set_permissions(&containers, mode(0o000)).unwrap();
        let verdict = fda_verdict(&[stocks], &missing);
        std::fs::set_permissions(&containers, mode(0o755)).unwrap();
        assert_eq!(verdict, ("not_granted", 1));
    }

    #[test]
    fn panic_messages_are_text() {
        let text: Box<dyn Any + Send> = Box::new("static text");
        assert_eq!(panic_text(text.as_ref()), "static text");
        let owned: Box<dyn Any + Send> = Box::new(format!("owned {}", 1));
        assert_eq!(panic_text(owned.as_ref()), "owned 1");
        let other: Box<dyn Any + Send> = Box::new(42u32);
        assert_eq!(panic_text(other.as_ref()), "(no message)");
        // As a real panic delivers it.
        let caught = std::panic::catch_unwind(|| panic!("caught {}", 2)).unwrap_err();
        assert_eq!(panic_text(caught.as_ref()), "caught 2");
    }
}
