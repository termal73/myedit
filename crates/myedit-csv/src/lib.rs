//! # myedit-csv
//!
//! CSV / TSV editing engine of **My Edit**, UI-independent and built for
//! multi-GB documents:
//!
//! * [`record`]: RFC 4180 records (lenient with bad quoting), quoting, the
//!   editable [`record::Row`] and a bounded-memory record stream over a
//!   [`myedit_core::Snapshot`] (records may span several lines).
//! * [`ops`]: column tools (insert, delete, move, duplicate, combine,
//!   split, fill, trim, case, re-quote, align, convert, header…) as
//!   [`ops::RowOp`]s rewritten into a [`myedit_core::ReplacePlan`]: one undo
//!   step, new text spilled to a temp file past 256 MB.
//! * [`sort`]: multi-key sort (text, natural, numeric, date, length) and
//!   removal of duplicate rows by key columns, through the external merge
//!   sort of [`extsort`].
//! * [`validate`]: background syntax check (column counts, quotes) and
//!   record-start checkpoints for random access.
//! * [`analyze`]: sampled column widths and per-column statistics.
//! * [`pivot`], [`join`]: pivot / unpivot and joins of two CSV documents,
//!   sort-based so memory stays bounded.
//! * [`flashfill`]: programs learnt from examples (Flash Fill).

use std::fmt;
use std::io;
use std::path::PathBuf;

pub mod analyze;
pub mod extsort;
pub mod flashfill;
pub mod join;
pub mod ops;
pub mod pivot;
pub mod record;
pub mod sort;
pub mod validate;
pub mod values;

pub use myedit_json::{sniff_csv, CsvDialect};

/// Why a CSV operation failed (Spanish message, ready for the user).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CsvError(pub String);

impl CsvError {
    pub fn new(m: impl Into<String>) -> CsvError {
        CsvError(m.into())
    }

    pub fn cancelled() -> CsvError {
        CsvError("Operación cancelada".into())
    }

    pub fn is_cancelled(&self) -> bool {
        self.0 == "Operación cancelada"
    }
}

impl fmt::Display for CsvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CsvError {}

impl From<io::Error> for CsvError {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::Interrupted {
            return CsvError::cancelled();
        }
        // Errors raised as io::Error::other(CsvError) come back as they were.
        if let Some(inner) = e.get_ref().and_then(|i| i.downcast_ref::<CsvError>()) {
            return inner.clone();
        }
        CsvError(format!("Error de E/S: {e}"))
    }
}

impl From<CsvError> for io::Error {
    fn from(e: CsvError) -> Self {
        if e.is_cancelled() {
            io::Error::new(io::ErrorKind::Interrupted, e)
        } else {
            io::Error::other(e)
        }
    }
}

/// Short Spanish name of a dialect: "CSV (coma)", "TSV", "DSV (|)".
pub fn dialect_name(d: &CsvDialect) -> String {
    match d.delimiter {
        b',' => "CSV (coma)".into(),
        b';' => "CSV (punto y coma)".into(),
        b'\t' => "TSV (tabulador)".into(),
        b'|' => "DSV (barra vertical)".into(),
        c => format!("DSV («{}»)", c as char),
    }
}

/// A new file for the output of a job (pivot, join, statistics…) in
/// `%TEMP%\MyEdit`: `<stem>-<what>-<timestamp>.<ext>`.
pub fn output_path(stem: &str, what: &str, ext: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("MyEdit");
    let _ = std::fs::create_dir_all(&dir);
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let mut n = 0;
    loop {
        let suffix = if n == 0 {
            String::new()
        } else {
            format!("-{n}")
        };
        let p = dir.join(format!("{stem}-{what}-{t}{suffix}.{ext}"));
        if !p.exists() {
            return p;
        }
        n += 1;
    }
}
