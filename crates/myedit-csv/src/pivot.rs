//! Pivot table and unpivot, writing a new CSV document.
//!
//! The pivot is sort-based so memory stays bounded for any number of row
//! groups: every data row becomes an entry keyed by its row-key values
//! (external merge sort with temp files), carrying its column-key and
//! value; the sorted entries are then aggregated group by group. Only the
//! distinct values of the column key are kept in memory (at most
//! [`MAX_PIVOT_COLUMNS`]).

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64};

use myedit_core::Snapshot;
use myedit_json::CsvDialect;

use crate::extsort::{Entry, ExtSorter, Key, KeyOrder, SortConfig};
use crate::record::{for_each_record, format_record, Row};
use crate::values::{format_number, parse_number};
use crate::CsvError;

/// Most distinct values of the column key (output columns).
pub const MAX_PIVOT_COLUMNS: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Agg {
    Count,
    Sum,
    Avg,
    Min,
    Max,
    CountDistinct,
}

impl Agg {
    pub const ALL: [Agg; 6] = [
        Agg::Count,
        Agg::Sum,
        Agg::Avg,
        Agg::Min,
        Agg::Max,
        Agg::CountDistinct,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Agg::Count => "Recuento",
            Agg::Sum => "Suma",
            Agg::Avg => "Media",
            Agg::Min => "Mínimo",
            Agg::Max => "Máximo",
            Agg::CountDistinct => "Recuento de distintos",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PivotSpec {
    /// Columns whose values make the output rows.
    pub rows: Vec<usize>,
    /// Column whose values make the output columns (`None`: one column).
    pub column: Option<usize>,
    /// Column aggregated (`None`: count rows).
    pub value: Option<usize>,
    pub agg: Agg,
    /// Add a "Total" column (aggregate over all column keys).
    pub total: bool,
}

#[derive(Clone, Debug, Default)]
struct Acc {
    n: u64,
    nums: u64,
    sum: f64,
    min: Option<f64>,
    max: Option<f64>,
    distinct: std::collections::HashSet<String>,
}

impl Acc {
    fn add(&mut self, v: &str, agg: Agg, dc: bool) {
        self.n += 1;
        match agg {
            Agg::Count => {}
            Agg::CountDistinct => {
                if self.distinct.len() < 1_000_000 {
                    self.distinct.insert(v.to_string());
                }
            }
            _ => {
                if let Some(x) = parse_number(v, dc) {
                    self.nums += 1;
                    self.sum += x;
                    self.min = Some(self.min.map_or(x, |m| m.min(x)));
                    self.max = Some(self.max.map_or(x, |m| m.max(x)));
                }
            }
        }
    }

    fn result(&self, agg: Agg, dc: bool) -> String {
        match agg {
            Agg::Count => {
                if self.n == 0 {
                    String::new()
                } else {
                    self.n.to_string()
                }
            }
            Agg::CountDistinct => {
                if self.n == 0 {
                    String::new()
                } else {
                    self.distinct.len().to_string()
                }
            }
            Agg::Sum if self.nums > 0 => format_number(self.sum, dc),
            Agg::Avg if self.nums > 0 => format_number(self.sum / self.nums as f64, dc),
            Agg::Min => self.min.map_or(String::new(), |x| format_number(x, dc)),
            Agg::Max => self.max.map_or(String::new(), |x| format_number(x, dc)),
            _ => String::new(),
        }
    }
}

fn encode_payload(col: &str, val: &str) -> Vec<u8> {
    let mut p = Vec::with_capacity(col.len() + val.len() + 4);
    p.extend_from_slice(&(col.len() as u32).to_le_bytes());
    p.extend_from_slice(col.as_bytes());
    p.extend_from_slice(val.as_bytes());
    p
}

fn decode_payload(p: &[u8]) -> (&str, &str) {
    let n = u32::from_le_bytes([p[0], p[1], p[2], p[3]]) as usize;
    let col = std::str::from_utf8(&p[4..4 + n]).unwrap_or("");
    let val = std::str::from_utf8(&p[4 + n..]).unwrap_or("");
    (col, val)
}

/// Builds the pivot table of `snap` into `out` (CSV with `d`); returns the
/// number of output rows.
pub fn pivot(
    snap: &Snapshot,
    d: &CsvDialect,
    spec: &PivotSpec,
    cfg: SortConfig,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
    out: &mut dyn Write,
) -> Result<u64, CsvError> {
    if spec.rows.is_empty() {
        return Err(CsvError::new("Elige al menos una columna para las filas"));
    }
    let mut sorter = ExtSorter::new(vec![KeyOrder::default(); spec.rows.len()], cfg);
    let mut names: Vec<String> = Vec::new();
    let mut colkeys: BTreeMap<String, usize> = BTreeMap::new();
    let mut row = Row::default();
    let mut err: Option<CsvError> = None;
    let done = for_each_record(snap, 0..snap.len(), d, cancel, progress, |r| {
        if r.bytes.is_empty() {
            return true;
        }
        row.load(&r, d);
        if row.header {
            names = row.values(d);
            return true;
        }
        let ck = spec
            .column
            .map(|c| row.value(c, d).into_owned())
            .unwrap_or_default();
        if spec.column.is_some() && !colkeys.contains_key(&ck) {
            if colkeys.len() >= MAX_PIVOT_COLUMNS {
                err = Some(CsvError::new(format!(
                    "La columna elegida para las columnas tiene más de {MAX_PIVOT_COLUMNS} valores distintos"
                )));
                return false;
            }
            colkeys.insert(ck.clone(), 0);
        }
        let val = spec
            .value
            .map(|c| row.value(c, d).into_owned())
            .unwrap_or_default();
        let keys = spec
            .rows
            .iter()
            .map(|&c| Key::Text(row.value(c, d).into_owned()))
            .collect();
        if let Err(e) = sorter.push(Entry {
            keys,
            seq: r.index,
            payload: encode_payload(&ck, &val),
        }) {
            err = Some(e.into());
            return false;
        }
        true
    })?;
    if let Some(e) = err {
        return Err(e);
    }
    if !done {
        return Err(CsvError::cancelled());
    }
    for (i, v) in colkeys.values_mut().enumerate() {
        *v = i;
    }
    let ncols = colkeys.len().max(1);
    let name = |c: usize| {
        names
            .get(c)
            .filter(|n| !n.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| format!("Columna {}", c + 1))
    };
    let mut head: Vec<String> = spec.rows.iter().map(|&c| name(c)).collect();
    let what = match spec.value {
        Some(v) => format!("{} de {}", spec.agg.label(), name(v)),
        None => spec.agg.label().to_string(),
    };
    if spec.column.is_some() {
        head.extend(colkeys.keys().map(|k| {
            if k.is_empty() {
                "(vacío)".to_string()
            } else {
                k.clone()
            }
        }));
        if spec.total {
            head.push(format!("Total ({what})"));
        }
    } else {
        head.push(what);
    }
    let eol = "\r\n";
    write!(out, "{}{eol}", format_record(&head, d))?;
    let dc = d.decimal_comma;
    let mut sorted = sorter.finish()?;
    let mut group: Option<Vec<Key>> = None;
    let mut accs: Vec<Acc> = vec![Acc::default(); ncols];
    let mut total = Acc::default();
    let mut rows = 0u64;
    let flush = |keys: &[Key],
                 accs: &mut Vec<Acc>,
                 total: &mut Acc,
                 out: &mut dyn Write|
     -> std::io::Result<()> {
        let mut cells: Vec<String> = keys
            .iter()
            .map(|k| match k {
                Key::Text(s) => s.clone(),
                _ => String::new(),
            })
            .collect();
        cells.extend(accs.iter().map(|a| a.result(spec.agg, dc)));
        if spec.column.is_some() && spec.total {
            cells.push(total.result(spec.agg, dc));
        }
        write!(out, "{}{eol}", format_record(&cells, d))?;
        for a in accs.iter_mut() {
            *a = Acc::default();
        }
        *total = Acc::default();
        Ok(())
    };
    while let Some(e) = sorted.next_entry()? {
        if group.as_ref().is_some_and(|g| *g != e.keys) {
            let g = group.take().expect("checked");
            flush(&g, &mut accs, &mut total, out)?;
            rows += 1;
        }
        if group.is_none() {
            group = Some(e.keys.clone());
        }
        let (ck, val) = decode_payload(&e.payload);
        let i = colkeys.get(ck).copied().unwrap_or(0);
        accs[i].add(val, spec.agg, dc);
        if spec.total {
            total.add(val, spec.agg, dc);
        }
    }
    if let Some(g) = group {
        flush(&g, &mut accs, &mut total, out)?;
        rows += 1;
    }
    Ok(rows)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnpivotSpec {
    /// Columns copied to every output row.
    pub ids: Vec<usize>,
    /// Columns turned into rows (empty: every column that is not an id).
    pub values: Vec<usize>,
    pub attr_name: String,
    pub value_name: String,
    pub skip_empty: bool,
}

/// Columns into rows: each data row gives one row per value column
/// `(ids…, column name, value)`. Streaming.
pub fn unpivot(
    snap: &Snapshot,
    d: &CsvDialect,
    spec: &UnpivotSpec,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
    out: &mut dyn Write,
) -> Result<u64, CsvError> {
    let mut names: Vec<String> = Vec::new();
    let mut row = Row::default();
    let mut rows = 0u64;
    let mut err: Option<std::io::Error> = None;
    let mut header_written = false;
    let eol = "\r\n";
    let done = for_each_record(snap, 0..snap.len(), d, cancel, progress, |r| {
        if r.bytes.is_empty() {
            return true;
        }
        row.load(&r, d);
        let width = row.len().max(names.len());
        let values: Vec<usize> = if spec.values.is_empty() {
            (0..width).filter(|c| !spec.ids.contains(c)).collect()
        } else {
            spec.values.clone()
        };
        let name = |names: &[String], c: usize| {
            names
                .get(c)
                .filter(|n| !n.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| format!("Columna {}", c + 1))
        };
        let res: std::io::Result<()> = (|| {
            if !header_written {
                header_written = true;
                if row.header {
                    names = row.values(d);
                }
                let mut h: Vec<String> = spec.ids.iter().map(|&c| name(&names, c)).collect();
                h.push(spec.attr_name.clone());
                h.push(spec.value_name.clone());
                write!(out, "{}{eol}", format_record(&h, d))?;
                if row.header {
                    return Ok(());
                }
            }
            let ids: Vec<String> = spec
                .ids
                .iter()
                .map(|&c| row.value(c, d).into_owned())
                .collect();
            for &c in &values {
                let v = row.value(c, d);
                if spec.skip_empty && v.trim().is_empty() {
                    continue;
                }
                let mut cells = ids.clone();
                cells.push(name(&names, c));
                cells.push(v.into_owned());
                write!(out, "{}{eol}", format_record(&cells, d))?;
                rows += 1;
            }
            Ok(())
        })();
        if let Err(e) = res {
            err = Some(e);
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
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use myedit_core::Document;

    const T: &str = "region,year,sales\nN,2023,10\nS,2023,5\nN,2024,7\nN,2023,1\nS,2024,x\n";

    fn piv(spec: &PivotSpec, mem: usize) -> String {
        let mut doc = Document::from_text(T);
        let snap = doc.snapshot();
        let mut out = Vec::new();
        pivot(
            &snap,
            &CsvDialect::default(),
            spec,
            SortConfig {
                mem_limit: mem,
                ..SortConfig::default()
            },
            None,
            None,
            &mut out,
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn pivot_sum_and_count() {
        let spec = PivotSpec {
            rows: vec![0],
            column: Some(1),
            value: Some(2),
            agg: Agg::Sum,
            total: true,
        };
        let want = "region,2023,2024,Total (Suma de sales)\r\nN,11,7,18\r\nS,5,,5\r\n";
        assert_eq!(piv(&spec, 1 << 20), want);
        assert_eq!(piv(&spec, 32), want, "spilled runs give the same table");
        let spec = PivotSpec {
            rows: vec![1],
            column: None,
            value: None,
            agg: Agg::Count,
            total: false,
        };
        assert_eq!(piv(&spec, 1 << 20), "year,Recuento\r\n2023,3\r\n2024,2\r\n");
    }

    #[test]
    fn unpivot_rows() {
        let mut doc = Document::from_text("id,a,b\n1,x,\n2,y,z\n");
        let snap = doc.snapshot();
        let mut out = Vec::new();
        let n = unpivot(
            &snap,
            &CsvDialect::default(),
            &UnpivotSpec {
                ids: vec![0],
                values: vec![],
                attr_name: "atributo".into(),
                value_name: "valor".into(),
                skip_empty: true,
            },
            None,
            None,
            &mut out,
        )
        .unwrap();
        assert_eq!(n, 3);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "id,atributo,valor\r\n1,a,x\r\n2,a,y\r\n2,b,z\r\n"
        );
    }
}
