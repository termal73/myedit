//! # myedit-grep
//!
//! "Buscar en archivos" / "Reemplazar en archivos" for My Edit.
//!
//! * [`GrepSearch::start`] walks a folder in parallel (the `ignore` crate;
//!   `.gitignore` optional), applies include / exclude globs, skips binary
//!   files (NUL sniff) and files over a size limit, detects each file's
//!   encoding with the editor's detector and searches it with the editor's
//!   own [`Matcher`] (same case / regex / whole-word semantics and engines).
//!   Files up to 16 MiB are read whole; bigger ones are opened as a
//!   [`myedit_core::Document`] and searched with its parallel find-all, so
//!   huge files use the editor's memory-mapped / unbuffered strategy and
//!   memory stays bounded.
//! * Results stream per file through a bounded channel (back-pressure keeps
//!   memory bounded when the consumer is slow); the search is cancellable
//!   and exposes live [`Progress`].
//! * [`GrepReplace::start`] applies a replacement to the files of a previous
//!   search with the editor's save path ([`myedit_core::Document`]: temp
//!   file + fsync + atomic rename, encoding / BOM / line endings preserved).
//!   A file that changed since it was scanned is refused, nothing outside the
//!   chosen folder is ever touched and an optional `.bak` copy is made first.

mod filter;
mod replace;
mod scan;
mod search;

use std::ops::Range;
use std::path::PathBuf;
use std::time::SystemTime;

pub use myedit_core::{ReadMode, SearchError, SearchMode, SearchQuery};
pub use replace::{
    GrepReplace, ReplaceEvent, ReplaceFile, ReplaceOptions, ReplaceOutcome, ReplaceSummary,
};
pub use scan::{looks_binary, SMALL_FILE};
pub use search::{GrepEvent, GrepSearch, GrepSummary, Progress};

/// What to search and where.
#[derive(Clone, Debug)]
pub struct GrepOptions {
    pub root: PathBuf,
    pub query: SearchQuery,
    /// Globs separated by `;`, `,` or newlines (empty: every file). A glob
    /// without `/` matches the file name, otherwise the path relative to
    /// `root`.
    pub include: String,
    /// Same syntax; matching files and folders are skipped.
    pub exclude: String,
    /// Honour `.gitignore` / `.ignore` files.
    pub respect_gitignore: bool,
    /// Also search hidden files and folders.
    pub include_hidden: bool,
    /// Skip files bigger than this many bytes (0: no limit).
    pub max_file_size: u64,
    /// Worker threads (0: automatic).
    pub threads: usize,
    /// Hits kept per file (the per-file count stays exact).
    pub max_hits_per_file: usize,
    pub read_mode: ReadMode,
    /// Only files modified at or after this time.
    pub modified_after: Option<std::time::SystemTime>,
    /// Only files modified at or before this time.
    pub modified_before: Option<std::time::SystemTime>,
}

impl GrepOptions {
    pub fn new(root: impl Into<PathBuf>, query: SearchQuery) -> GrepOptions {
        GrepOptions {
            root: root.into(),
            query,
            include: String::new(),
            exclude: String::new(),
            respect_gitignore: false,
            include_hidden: false,
            max_file_size: 0,
            threads: 0,
            max_hits_per_file: 5000,
            read_mode: ReadMode::default(),
            modified_after: None,
            modified_before: None,
        }
    }
}

/// One match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    /// 1-based line.
    pub line: u64,
    /// 1-based column in characters (0 when unknown).
    pub column: u32,
    /// 0-based byte offset of the match inside its line (in the UTF-8 text
    /// the editor shows) and its length in bytes.
    pub byte_col: u32,
    pub len: u32,
    /// The line, clipped around the match.
    pub preview: String,
    /// The match inside `preview`.
    pub highlight: Range<usize>,
}

/// The matches of one file, delivered as soon as the file is scanned.
#[derive(Clone, Debug)]
pub struct FileResult {
    pub path: PathBuf,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub encoding: String,
    /// Exact number of matches in the file.
    pub count: u64,
    pub hits: Vec<Hit>,
    /// `count` is bigger than `hits.len()`.
    pub truncated: bool,
}
