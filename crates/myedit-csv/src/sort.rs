//! Sorting rows by one or more columns and removing duplicate rows by key
//! columns, with bounded memory (external merge sort with temp files).

use std::sync::atomic::{AtomicBool, AtomicU64};

use myedit_core::{ReplacePlan, Snapshot};
use myedit_json::CsvDialect;

use crate::extsort::{Entry, ExtSorter, Key, KeyOrder, SortConfig};
use crate::ops::{rewrite_plan, RowOp, RowSink};
use crate::record::{for_each_record, Row};
use crate::values::{parse_date, parse_number};
use crate::CsvError;

/// How one key column compares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyType {
    /// Code point order.
    Text,
    /// Ignoring case.
    NoCase,
    /// Digit runs by value (`a2` < `a10`).
    Natural,
    /// As numbers (decimal comma per dialect); others first.
    Number,
    /// As dates / date-times; others first.
    Date,
    /// By length in characters.
    Length,
}

impl KeyType {
    pub const ALL: [KeyType; 6] = [
        KeyType::Text,
        KeyType::NoCase,
        KeyType::Natural,
        KeyType::Number,
        KeyType::Date,
        KeyType::Length,
    ];

    pub fn label(self) -> &'static str {
        match self {
            KeyType::Text => "Texto",
            KeyType::NoCase => "Texto (sin mayúsculas)",
            KeyType::Natural => "Natural (a2 < a10)",
            KeyType::Number => "Número",
            KeyType::Date => "Fecha",
            KeyType::Length => "Longitud",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SortKeySpec {
    pub col: usize,
    pub ty: KeyType,
    pub desc: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SortSpec {
    pub keys: Vec<SortKeySpec>,
    /// Keep only the first row of each set of equal keys.
    pub unique: bool,
}

/// The sort key of a value.
pub fn key_of(v: &str, ty: KeyType, decimal_comma: bool) -> Key {
    match ty {
        KeyType::Text | KeyType::Natural => Key::Text(v.to_string()),
        KeyType::NoCase => Key::Text(v.to_lowercase()),
        KeyType::Number => parse_number(v, decimal_comma).map_or(Key::Missing, Key::Num),
        KeyType::Date => parse_date(v).map_or(Key::Missing, Key::Num),
        KeyType::Length => Key::Num(v.chars().count() as f64),
    }
}

fn orders(spec: &SortSpec) -> Vec<KeyOrder> {
    spec.keys
        .iter()
        .map(|k| KeyOrder {
            natural: k.ty == KeyType::Natural,
            desc: k.desc,
        })
        .collect()
}

fn keys_of(row: &Row, spec: &SortSpec, d: &CsvDialect) -> Vec<Key> {
    spec.keys
        .iter()
        .map(|k| key_of(&row.value(k.col, d), k.ty, d.decimal_comma))
        .collect()
}

/// Sorts the data rows (the header stays first; blank lines go to the
/// end). Plan of the whole document: one undo step.
pub fn sort_plan(
    snap: &Snapshot,
    d: &CsvDialect,
    spec: &SortSpec,
    cfg: SortConfig,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
) -> Result<ReplacePlan, CsvError> {
    if spec.keys.is_empty() {
        return Err(CsvError::new("Elige al menos una columna para ordenar"));
    }
    let mut sorter = ExtSorter::new(orders(spec), cfg);
    let mut header: Option<(Vec<u8>, Vec<u8>)> = None;
    let mut blanks = 0u64;
    let mut eol: Option<Vec<u8>> = None;
    let mut last_terminated = false;
    let mut row = Row::default();
    let mut err = None;
    let done = for_each_record(snap, 0..snap.len(), d, cancel, progress, |r| {
        if eol.is_none() && !r.eol.is_empty() {
            eol = Some(r.eol.to_vec());
        }
        last_terminated = !r.eol.is_empty();
        if d.header && r.index == 0 {
            header = Some((r.bytes.to_vec(), r.eol.to_vec()));
            return true;
        }
        if r.bytes.is_empty() {
            blanks += 1;
            return true;
        }
        row.load(&r, d);
        let e = Entry {
            keys: keys_of(&row, spec, d),
            seq: r.index,
            payload: r.bytes.to_vec(),
        };
        if let Err(x) = sorter.push(e) {
            err = Some(x);
            return false;
        }
        true
    })?;
    if let Some(e) = err {
        return Err(e.into());
    }
    if !done {
        return Err(CsvError::cancelled());
    }
    let eol = eol.unwrap_or_else(|| b"\n".to_vec());
    let ords = orders(spec);
    let mut sorted = sorter.finish()?;
    let plan = snap.plan_replace_stream(0..snap.len(), |emit| {
        let mut first = true;
        let mut put = |b: &[u8], emit: &mut dyn FnMut(&[u8])| {
            if !first {
                emit(&eol);
            }
            first = false;
            emit(b);
        };
        if let Some((h, _)) = &header {
            put(h, emit);
        }
        let mut last: Option<Vec<Key>> = None;
        while let Some(e) = sorted.next_entry()? {
            if spec.unique {
                if last
                    .as_ref()
                    .is_some_and(|l| crate::extsort::cmp_keys(l, &e.keys, &ords).is_eq())
                {
                    continue;
                }
                last = Some(e.keys.clone());
            }
            put(&e.payload, emit);
        }
        for _ in 0..blanks {
            put(b"", emit);
        }
        if last_terminated && !first {
            emit(&eol);
        }
        Ok(())
    })?;
    Ok(plan)
}

/// Keeps the rows whose bit is set (bit per record index).
struct KeepRows {
    dup: Vec<u64>,
    removed: u64,
}

impl RowOp for KeepRows {
    fn row(&mut self, row: &mut Row, out: &mut RowSink<'_>) -> Result<(), CsvError> {
        let i = row.index as usize;
        if self
            .dup
            .get(i / 64)
            .is_some_and(|w| (w >> (i % 64)) & 1 == 1)
        {
            self.removed += 1;
            return Ok(());
        }
        out.push(row);
        Ok(())
    }
}

/// Rows whose `key_cols` values repeat an earlier row's: their record
/// indexes as a bit set, and how many. Pass 1 of [`dedupe_plan`] (an
/// external sort of the keys only).
pub fn duplicate_rows(
    snap: &Snapshot,
    d: &CsvDialect,
    key_cols: &[usize],
    ignore_case: bool,
    cfg: SortConfig,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
) -> Result<(Vec<u64>, u64), CsvError> {
    let ty = if ignore_case {
        KeyType::NoCase
    } else {
        KeyType::Text
    };
    let spec = SortSpec {
        keys: key_cols
            .iter()
            .map(|&col| SortKeySpec {
                col,
                ty,
                desc: false,
            })
            .collect(),
        unique: false,
    };
    let mut sorter = ExtSorter::new(orders(&spec), cfg);
    let mut row = Row::default();
    let mut err = None;
    let mut records = 0u64;
    let done = for_each_record(snap, 0..snap.len(), d, cancel, progress, |r| {
        records = r.index + 1;
        if (d.header && r.index == 0) || r.bytes.is_empty() {
            return true;
        }
        row.load(&r, d);
        let keys = if key_cols.is_empty() {
            vec![Key::Text(String::from_utf8_lossy(r.bytes).into_owned())]
        } else {
            keys_of(&row, &spec, d)
        };
        if let Err(x) = sorter.push(Entry {
            keys,
            seq: r.index,
            payload: Vec::new(),
        }) {
            err = Some(x);
            return false;
        }
        true
    })?;
    if let Some(e) = err {
        return Err(e.into());
    }
    if !done {
        return Err(CsvError::cancelled());
    }
    let ords = orders(&spec);
    let mut sorted = sorter.finish()?;
    let mut bits = vec![0u64; (records as usize).div_ceil(64)];
    let mut n = 0;
    let mut last: Option<Vec<Key>> = None;
    while let Some(e) = sorted.next_entry()? {
        if last
            .as_ref()
            .is_some_and(|l| crate::extsort::cmp_keys(l, &e.keys, &ords).is_eq())
        {
            let i = e.seq as usize;
            bits[i / 64] |= 1 << (i % 64);
            n += 1;
        } else {
            last = Some(e.keys);
        }
    }
    Ok((bits, n))
}

/// Removes the rows whose key columns (all columns when empty) repeat an
/// earlier row, keeping the first of each in place. Returns the plan and
/// the number of rows removed.
#[allow(clippy::too_many_arguments)]
pub fn dedupe_plan(
    snap: &Snapshot,
    d: &CsvDialect,
    key_cols: &[usize],
    ignore_case: bool,
    eol: &[u8],
    cfg: SortConfig,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
) -> Result<(ReplacePlan, u64), CsvError> {
    let (dup, n) = duplicate_rows(snap, d, key_cols, ignore_case, cfg, cancel, progress)?;
    let mut op = KeepRows { dup, removed: 0 };
    let plan = rewrite_plan(snap, d, d, eol, &mut op, cancel, progress)?;
    Ok((plan, n))
}

#[cfg(test)]
mod tests {
    use super::*;
    use myedit_core::Document;

    fn apply(text: &str, f: impl FnOnce(&Snapshot) -> ReplacePlan) -> String {
        let mut doc = Document::from_text(text);
        let snap = doc.snapshot();
        let plan = f(&snap);
        doc.apply_replace_plan(plan).unwrap();
        let out = doc.text(0..doc.byte_len()).into_owned();
        doc.undo();
        assert_eq!(doc.text(0..doc.byte_len()), text, "one undo step");
        out
    }

    #[test]
    fn multi_key_typed_sort() {
        let t = "name,n,date\r\nb,10,02/01/2024\r\na,9,2024-01-03\r\nb,9,01/01/2024\r\n\"c\r\nx\",,\r\n";
        let spec = SortSpec {
            keys: vec![
                SortKeySpec {
                    col: 0,
                    ty: KeyType::Text,
                    desc: false,
                },
                SortKeySpec {
                    col: 1,
                    ty: KeyType::Number,
                    desc: true,
                },
            ],
            unique: false,
        };
        let d = CsvDialect::default();
        let out = apply(t, |s| {
            sort_plan(s, &d, &spec, SortConfig::default(), None, None).unwrap()
        });
        assert_eq!(
            out,
            "name,n,date\r\na,9,2024-01-03\r\nb,10,02/01/2024\r\nb,9,01/01/2024\r\n\"c\r\nx\",,\r\n"
        );
        let spec = SortSpec {
            keys: vec![SortKeySpec {
                col: 2,
                ty: KeyType::Date,
                desc: false,
            }],
            unique: false,
        };
        let out = apply(t, |s| {
            sort_plan(
                s,
                &d,
                &spec,
                SortConfig {
                    mem_limit: 64,
                    ..SortConfig::default()
                },
                None,
                None,
            )
            .unwrap()
        });
        assert_eq!(
            out,
            "name,n,date\r\n\"c\r\nx\",,\r\nb,9,01/01/2024\r\nb,10,02/01/2024\r\na,9,2024-01-03\r\n"
        );
    }

    #[test]
    fn dedupe_keeps_first_in_place() {
        let t = "k,v\nA,1\nb,2\na,3\nB,4\nc,5";
        let d = CsvDialect::default();
        let out = apply(t, |s| {
            dedupe_plan(s, &d, &[0], true, b"\n", SortConfig::default(), None, None)
                .unwrap()
                .0
        });
        assert_eq!(out, "k,v\nA,1\nb,2\nc,5");
        let out = apply(t, |s| {
            dedupe_plan(s, &d, &[0], false, b"\n", SortConfig::default(), None, None)
                .unwrap()
                .0
        });
        assert_eq!(out, t);
    }
}
