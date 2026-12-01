use crate::constants::NFD2NFC_SERVICE_LABEL;
use log::LevelFilter;
use oslog::OsLogger;
use std::sync::Once;

static INIT: Once = Once::new();

/// Send log messages to the macOS unified log under the service label (later calls
/// do nothing).
///
/// `verbose`: 0 => Error, 1 => Warn, 2 => Info, 3 => Debug, 4 or more => Trace.
pub fn init_logger(verbose: u8) {
    let log_level = match verbose {
        0 => LevelFilter::Error,
        1 => LevelFilter::Warn,
        2 => LevelFilter::Info,
        3 => LevelFilter::Debug,
        _ => LevelFilter::Trace,
    };

    INIT.call_once(|| {
        OsLogger::new(NFD2NFC_SERVICE_LABEL)
            .level_filter(log_level)
            .init()
            .expect("Failed to initialize OSLog logger");
    });
}
