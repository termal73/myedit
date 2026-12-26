//! # myedit-core
//!
//! Text engine of **My Edit**, built to open and edit multi-GB files
//! (100M+ lines) instantly.
//!
//! * The file is memory-mapped read-only; edits live in a persistent piece
//!   table (a B-tree of compact 16-byte pieces with cached byte/line-break
//!   counts), so every edit and offsetâ†”line query is O(log n) in the number
//!   of pieces.
//! * A sparse line index is built with SIMD `memchr` in a background thread
//!   and published progressively: the top of the file is readable as soon as
//!   [`Document::open`] returns while [`Document::line_count`] keeps growing.
//! * Undo/redo stores tree versions sharing all unchanged nodes, so an
//!   undo step costs only the nodes its edit copied and undo/redo is O(1).
//! * Search (plain/regex, case-insensitive, whole word; forward/backward)
//!   and "replace all" work in windows over the pieces, never copying the
//!   file. "Find all" runs on all cores and streams matches (with line
//!   numbers and previews) in document order while it scans.
//! * Saving streams the pieces into a temp file next to the target, fsyncs
//!   and atomically renames it over the original.
//! * Files that do not comfortably fit in RAM are read by bulk passes
//!   (indexing, search, replace, save, JSON scans) with unbuffered I/O
//!   instead of through the mapping, so memory stays bounded and the disk
//!   runs at full sequential speed (see [`ReadMode`]).
//!
//! ```
//! use myedit_core::{Document, SearchQuery};
//!
//! let mut doc = Document::from_text("hello\r\nworld\n");
//! doc.insert(5, ", big").unwrap();
//! assert_eq!(doc.line(0).as_deref(), Some("hello, big"));
//! assert_eq!(doc.line_count().known, 3);
//! let m = SearchQuery::plain("world").compile().unwrap();
//! assert_eq!(doc.find_next(&m, 0), Some(12..17));
//! doc.undo();
//! assert_eq!(doc.line(0).as_deref(), Some("hello"));
//! ```
//!
//! UI integration: call [`Document::poll`] once per frame and redraw on the
//! returned [`DocEvent`]s; render visible lines with [`Document::line`] or
//! [`Document::line_slice`].

mod change_log;
mod direct;
mod document;
mod encoding;
mod engines;
mod fastscan;
mod find_all;
mod index;
mod line_scan;
mod lines;
mod search;
#[cfg(unix)]
mod sigbus_unix;
mod source;
#[cfg(unix)]
mod source_unix;
pub mod transform;
mod tree;
pub mod utf7;
mod view;
pub mod warnchars;

pub use change_log::EditSpan;
pub use direct::ReadMode;
pub use document::{
    rebuild_from_delta, DeltaSeg, DocEvent, Document, EditDelta, EditError, LineEdit, LoadState,
    OpenOptions, ReplacePhase, ReplacePlan, ReplaceProgress, SaveConflict, SaveMethod, SaveOptions,
    SaveReport, Snapshot, StagedSave, StagedSaveHook, UndoKind, UndoStepInfo,
    DEFAULT_UNDO_DISK_LIMIT, DEFAULT_UNDO_LIMIT, LOCAL_MEMORY_LIMIT, MAX_LINE_FETCH,
};
pub use encoding::{detect_encoding, Encoding, LineEnding, Transcoder, INLINE_TRANSCODE_LIMIT};
pub use index::{hold_index, release_index};
pub use line_scan::{LineChunk, LineScan, MAX_SCAN_LINE};
pub use lines::LineDelta;
pub use search::{
    set_max_threads, FindAll, Matcher, Preview, SearchError, SearchHit, SearchMode, SearchQuery,
    DEFAULT_RESULT_CAP, MAX_HIGHLIGHT_MATCHES, PREVIEW_BYTES, REGEX_OVERLAP, WINDOW,
};
pub use source::{create_private, replace_private};
pub use source::{
    remove_stale_temp_files, remove_stale_temp_files_except, replace_file_with,
    replace_file_with_gate,
};
#[doc(hidden)]
pub use view::mapped_bytes_touched;
pub use view::{Chunks, LineCount, DISPLAY_SEGMENT_BYTES};

/// Re-exported so callers can name any [`Encoding::Other`] encoding.
pub use encoding_rs;
