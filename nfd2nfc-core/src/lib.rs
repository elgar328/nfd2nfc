// Every unsafe block says why it is sound.
#![warn(clippy::undocumented_unsafe_blocks)]

pub mod config;
pub mod constants;
pub(crate) mod dirread;
pub mod file_stamp;
pub mod logger;
pub mod normalizer;
pub mod protect;
pub mod scan;
pub mod utils;

// Re-export unicode normalization check functions
pub use unicode_normalization::{is_nfc, is_nfd};
