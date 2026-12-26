//! File tools of My Edit, independent of the UI: byte/line ranges of huge
//! files, splitting and combining files, checksums, text statistics and
//! Hunspell-format spell checking.
//!
//! Every long operation streams the data with bounded memory, reports its
//! progress through a [`Progress`] and can be cancelled from another thread.

/// A new file, never one that is there: a link with that name goes, not
/// what it points to.
pub(crate) fn create_fresh(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    std::fs::File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
}

pub mod combine;
mod common;
pub mod hash;
pub mod lines;
pub mod range;
pub mod spell;
pub mod split;
pub mod stats;

pub use common::{
    decode_to_utf8_vec, encode_str, encoding_by_name, newline_bytes, parse_size, sniff, Progress,
    Sniffed, ToolError, ToolResult,
};
