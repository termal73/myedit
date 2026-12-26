//! # myedit-json
//!
//! Structured records for **My Edit**: JSON documents, JSON Lines, CSV / TSV
//! files and SQL dumps (MySQL, PostgreSQL, SQLite), searched by field on
//! multi-GB files without ever materialising them.
//!
//! * [`detect_format`] picks the [`Format`] of a file; every format lays its
//!   records out in a [`Layout`] (JSON: [`Layout::build`], CSV:
//!   [`Layout::build_csv`], SQL: [`Layout::build_sql`]) and reads one record
//!   into the same value model, so the schema, filters, the query plans
//!   and exports are shared.
//! * Queries are written in the native language ([`parse_query`]) or in SQL
//!   ([`parse_sql`]), which compiles to the same [`Expr`] and adds a
//!   [`Plan`] (columns, ORDER BY, LIMIT, GROUP BY).
//!
//! * [`detect`] decides whether a buffer is a single JSON document or JSON
//!   Lines (by extension and content sniffing).
//! * [`Layout::build`] finds where the *records* are: the lines of a JSON
//!   Lines file, the elements of a top-level array, or the elements of the
//!   big array inside a top-level object (`{"data": [ ... ]}`). For arrays it
//!   runs two parallel structural passes (quote parity, then depth) so every
//!   4 MiB chunk can later be scanned independently.
//! * [`AnalysisJob`] infers the [`Schema`] (field paths, types, presence,
//!   numeric/length ranges, frequent values) in parallel, publishing partial
//!   results while it runs.
//! * [`Filter`] parses a small query language (see [`parse_query`]) or takes
//!   a structured [`Expr`]; [`FilterJob`] evaluates it in parallel and
//!   streams matching records **in file order**; [`ExportJob`] writes them
//!   to a file as a JSON array or JSON Lines.
//!
//! Everything reads through the [`Source`] trait, implemented for
//! [`myedit_core::Snapshot`] (zero-copy over the memory-mapped file) and for
//! in-memory buffers.
//!
//! ```
//! use std::sync::Arc;
//! use myedit_json::{detect, Filter, Layout, Mode, Control, collect_matches};
//!
//! let data: Arc<Vec<u8>> = Arc::new(b"{\"name\":\"Ana\",\"age\":31}\n{\"name\":\"Luis\",\"age\":25}\n".to_vec());
//! assert_eq!(detect(None, &data, data.len() as u64), Some(Mode::Lines));
//! let layout = Layout::build(&*data, Mode::Lines, &Control::default()).unwrap();
//! let filter = Filter::parse(".age >= 30 and .name ~ \"^A\"").unwrap();
//! let hits = collect_matches(&*data, &layout, &filter);
//! assert_eq!(hits.len(), 1);
//! assert_eq!(hits[0].line, 0);
//! ```

use std::borrow::Cow;
use std::ops::Range;

mod csv;
mod detect;
mod eval;
mod jobs;
mod plan;
mod pretty;
mod query;
mod records;
mod scan;
mod schema;
mod sql;
mod sqlq;
mod value;

pub use value::InvalidJson;

pub use csv::{delimiter_name, sniff_csv, split_row, CsvDialect, CsvLayout, MAX_COLUMNS};
pub use detect::{detect, Mode, SNIFF_BYTES};
pub use eval::bind_path;
pub use eval::Filter;
pub use jobs::{
    collect_matches, export_plan, export_to, plan_layout, run_plan, AnalysisJob, ExportFormat,
    ExportJob, FilterJob, Match, PlanResult, Stage, MAX_STORED_MATCHES,
};
pub use plan::{
    path_label, Agg, AggFunc, AggTable, Aggregate, Column, OrderKey, Plan, MAX_GROUPS, MAX_SORT,
};
pub use pretty::{minify, pretty, preview};
pub use query::{
    parse_path, parse_query, CmpOp, Cond, Expr, Func, Lit, Op, Path, Quant, QueryError, Seg, StrOp,
    TypeName,
};
pub use records::{
    classify_cell, detect_format, is_date, is_datetime, layout_col_types, layout_columns, ColType,
    Format,
};
pub use scan::{Container, Control, Layout, RecordKind, CHUNK, MAX_SINGLE_RECORD};
pub use sql::{row_texts, sniff_sql, ColSet, SqlDialect, SqlLayout, SqlTable};
pub use sqlq::{looks_like_sql, parse_sql, sql_path, to_sql, SelectItem, SqlQuery};

/// A record's fields for the preview: (name, display text, is null). JSON
/// records give their top-level fields; `None` if unreadable.
pub fn record_fields(
    layout: &Layout,
    bytes: &[u8],
    meta: u32,
) -> Option<Vec<(String, String, bool)>> {
    let reader = records::Reader::all(layout);
    let fields = match reader.fields(bytes, meta) {
        Some(Ok(f)) => f,
        Some(Err(_)) => return None,
        None => match value::parse(bytes, &value::Need::everything()).ok()? {
            value::JVal::Obj(f, _) => f,
            _ => return None,
        },
    };
    Some(
        fields
            .into_iter()
            .map(|(k, v)| {
                let null = matches!(v, value::JVal::Null);
                (k.into_owned(), records::display(&v), null)
            })
            .collect(),
    )
}

/// The projected columns of a record as (label, text); `None` if
/// unreadable.
pub fn project_record(
    layout: &Layout,
    columns: &[Column],
    bytes: &[u8],
    meta: u32,
) -> Option<Vec<(String, String)>> {
    let mut need = value::Need::default();
    for c in columns {
        need.add(&c.path);
    }
    let reader = records::Reader::new(layout, &need);
    let v = reader.value(bytes, meta, &need).ok()?;
    Some(
        plan::project(columns, &v)
            .into_iter()
            .map(|(k, v)| (k, plan::cell_text(&v)))
            .collect(),
    )
}
pub use schema::{JType, NodeStats, Schema, SchemaNode, TopValue};

/// Random-access bytes to scan: a document snapshot or an in-memory buffer.
pub trait Source: Send + Sync {
    /// Total length in bytes.
    fn len(&self) -> u64;
    /// Bytes of `range` (clamped to the length); borrowed when possible.
    fn read(&self, range: Range<u64>) -> Cow<'_, [u8]>;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Source for myedit_core::Snapshot {
    fn len(&self) -> u64 {
        myedit_core::Snapshot::len(self)
    }
    fn read(&self, range: Range<u64>) -> Cow<'_, [u8]> {
        self.bytes(range)
    }
}

impl Source for [u8] {
    fn len(&self) -> u64 {
        <[u8]>::len(self) as u64
    }
    fn read(&self, range: Range<u64>) -> Cow<'_, [u8]> {
        let len = <[u8]>::len(self) as u64;
        let end = range.end.min(len);
        let start = range.start.min(end);
        Cow::Borrowed(&self[start as usize..end as usize])
    }
}

impl Source for Vec<u8> {
    fn len(&self) -> u64 {
        self.as_slice().len() as u64
    }
    fn read(&self, range: Range<u64>) -> Cow<'_, [u8]> {
        self.as_slice().read(range)
    }
}
