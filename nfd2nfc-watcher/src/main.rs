mod exe;
mod fsevents;
mod handler;
mod resume;
mod scanner;
mod watcher;
use log::{debug, warn};
use nfd2nfc_core::config;
use nfd2nfc_core::constants::{CONFIG_PATH, HEARTBEAT_PATH, HOME_DIR};
use nfd2nfc_core::logger::init_logger;
use once_cell::sync::Lazy;

#[tokio::main]
async fn main() {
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

    // Looking at a cloud placeholder must never download it.
    scanner::set_process_io_policy();

    // Force HOME_DIR initialization via lazy singleton.
    // If HOME is not set, exit normally (code 0) to prevent auto-restart.
    Lazy::force(&HOME_DIR);

    // Load the configuration file. On error, use empty config (no watch paths);
    // the file is checked again whenever it changes. Its stamp is taken first, so a
    // change made while it is read is noticed.
    let stamp = watcher::config_stamp();
    let loaded = watcher::load_config_file(&CONFIG_PATH);
    if let Some(e) = &loaded.error {
        warn!("Config load issue: {}", e);
    }

    // Initialize heartbeat: create directory and initial file
    if let Some(parent) = HEARTBEAT_PATH.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        warn!("Failed to create heartbeat directory: {}", e);
    }
    if let Err(e) = watcher::write_heartbeat(&watcher::heartbeat_text(&loaded.hash)) {
        warn!("Failed to write initial heartbeat file: {}", e);
    }
    debug!("Heartbeat file initialized: {}", HEARTBEAT_PATH.display());

    watcher::start_watcher(loaded, stamp).await;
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
    let home = match dirs::home_dir() {
        Some(h) => h,
        None => {
            println!("unknown");
            return 2;
        }
    };

    // FDA-protected paths to try in order.
    // If any is accessible → granted. If any exists but denied → not granted.
    // If none exist → unknown.
    let dir_paths = [
        home.join("Library/Containers/com.apple.stocks"), // macOS 12+
    ];
    let file_paths = [
        home.join("Library/Safari/CloudTabs.db"),
        home.join("Library/Messages/chat.db"),
        home.join("Library/Suggestions/snippets.db"),
    ];

    for path in &dir_paths {
        if path.exists() {
            match std::fs::read_dir(path) {
                Ok(_) => {
                    println!("granted");
                    return 0;
                }
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    println!("not_granted");
                    return 1;
                }
                Err(_) => continue,
            }
        }
    }

    for path in &file_paths {
        match std::fs::File::open(path) {
            Ok(_) => {
                println!("granted");
                return 0;
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                println!("not_granted");
                return 1;
            }
            Err(_) => continue,
        }
    }

    println!("unknown");
    2
}
