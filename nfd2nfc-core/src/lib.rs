pub mod config;
pub mod constants;
pub(crate) mod dirread;
pub mod logger;
pub mod normalizer;
pub mod protect;
pub mod scan;
pub mod utils;

// Re-export unicode normalization check functions
pub use unicode_normalization::{is_nfc, is_nfd};
