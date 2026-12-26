//! Column widths estimated from a sample, and per-column statistics.

use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64};

use myedit_core::Snapshot;
use myedit_json::CsvDialect;

use crate::record::{decode_str, for_each_record, records_in, split_fields, Row};
use crate::values::{format_number, parse_number};
use crate::CsvError;

/// Windows read by [`sample_widths`].
const SAMPLES: u64 = 48;
const WINDOW: u64 = 64 << 10;

/// Display width (characters of the longest line of the value, capped at
/// `cap`) of each column over a sample of the document: its start plus
/// windows spread over the whole file. Never reads more than ~3 MB, so it
/// is cheap even for huge files (run it off the UI thread anyway).
pub fn sample_widths(snap: &Snapshot, d: &CsvDialect, cap: usize) -> Vec<u16> {
    let len = snap.len();
    let mut w: Vec<u16> = Vec::new();
    let mut spans = Vec::new();
    let mut measure = |buf: &[u8], skip_first: bool| {
        let recs = records_in(buf, d, false);
        for (i, (r, _)) in recs.iter().enumerate() {
            if skip_first && i == 0 {
                continue;
            }
            let rec = &buf[r.clone()];
            if rec.is_empty() {
                continue;
            }
            split_fields(rec, d, &mut spans);
            if w.len() < spans.len() {
                w.resize(spans.len().min(myedit_json::MAX_COLUMNS), 0);
            }
            for (c, s) in spans.iter().enumerate().take(w.len()) {
                let v = decode_str(&rec[s.range()], d.quote);
                let n = v.lines().map(|l| l.chars().count()).max().unwrap_or(0);
                w[c] = w[c].max(n.min(cap) as u16);
            }
        }
    };
    let head = snap.bytes(0..len.min(WINDOW * 4));
    measure(&head, false);
    if len > WINDOW * 8 {
        for k in 1..SAMPLES {
            let at = len / SAMPLES * k;
            let buf = snap.bytes(at..(at + WINDOW).min(len));
            // Start after the first line break (likely a record start).
            if let Some(i) = memchr::memchr(b'\n', &buf) {
                measure(&buf[i + 1..], false);
            }
        }
    }
    w
}

/// Distinct values: exact (hashes) up to a cap, then a HyperLogLog
/// estimate.
struct Distinct {
    exact: Option<HashSet<u64>>,
    cap: usize,
    hll: Vec<u8>,
}

const HLL_BITS: u32 = 12;

impl Distinct {
    fn new(cap: usize) -> Distinct {
        Distinct {
            exact: Some(HashSet::new()),
            cap,
            hll: vec![0; 1 << HLL_BITS],
        }
    }

    fn add(&mut self, v: &str) {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        v.hash(&mut h);
        let x = h.finish();
        let idx = (x >> (64 - HLL_BITS)) as usize;
        let rest = (x << HLL_BITS) | (1 << (HLL_BITS - 1));
        let rank = rest.leading_zeros() as u8 + 1;
        if self.hll[idx] < rank {
            self.hll[idx] = rank;
        }
        if let Some(s) = &mut self.exact {
            s.insert(x);
            if s.len() > self.cap {
                self.exact = None;
            }
        }
    }

    /// (count, exact).
    fn count(&self) -> (u64, bool) {
        if let Some(s) = &self.exact {
            return (s.len() as u64, true);
        }
        let m = (1u64 << HLL_BITS) as f64;
        let sum: f64 = self.hll.iter().map(|&r| 2f64.powi(-(r as i32))).sum();
        let alpha = 0.7213 / (1.0 + 1.079 / m);
        let mut e = alpha * m * m / sum;
        let zeros = self.hll.iter().filter(|&&r| r == 0).count();
        if e <= 2.5 * m && zeros > 0 {
            e = m * (m / zeros as f64).ln();
        }
        (e.round() as u64, false)
    }
}

/// Statistics of one column.
pub struct ColumnStats {
    pub name: String,
    pub count: u64,
    pub empty: u64,
    distinct: Distinct,
    pub numbers: u64,
    pub sum: f64,
    pub min_num: f64,
    pub max_num: f64,
    pub min_text: Option<String>,
    pub max_text: Option<String>,
}

impl ColumnStats {
    fn new(name: String, cap: usize) -> ColumnStats {
        ColumnStats {
            name,
            count: 0,
            empty: 0,
            distinct: Distinct::new(cap),
            numbers: 0,
            sum: 0.0,
            min_num: f64::INFINITY,
            max_num: f64::NEG_INFINITY,
            min_text: None,
            max_text: None,
        }
    }

    fn add(&mut self, v: &str, decimal_comma: bool) {
        if v.trim().is_empty() {
            self.empty += 1;
            return;
        }
        self.count += 1;
        self.distinct.add(v);
        if let Some(x) = parse_number(v, decimal_comma) {
            self.numbers += 1;
            self.sum += x;
            self.min_num = self.min_num.min(x);
            self.max_num = self.max_num.max(x);
        }
        if self.min_text.as_deref().is_none_or(|m| v < m) {
            self.min_text = Some(v.chars().take(200).collect());
        }
        if self.max_text.as_deref().is_none_or(|m| v > m) {
            self.max_text = Some(v.chars().take(200).collect());
        }
    }

    /// (distinct count, exact).
    pub fn distinct(&self) -> (u64, bool) {
        self.distinct.count()
    }

    /// The column is numeric: every non-empty value is a number.
    pub fn numeric(&self) -> bool {
        self.count > 0 && self.numbers == self.count
    }
}

/// Statistics of every column (one streaming pass; bounded memory: exact
/// distinct counts up to a budget per column, estimated beyond).
pub fn column_stats(
    snap: &Snapshot,
    d: &CsvDialect,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
) -> Result<Vec<ColumnStats>, CsvError> {
    let mut cols: Vec<ColumnStats> = Vec::new();
    let mut row = Row::default();
    let mut names: Vec<String> = Vec::new();
    let done = for_each_record(snap, 0..snap.len(), d, cancel, progress, |r| {
        if r.bytes.is_empty() {
            return true;
        }
        row.load(&r, d);
        if row.header {
            names = row.values(d);
            return true;
        }
        while cols.len() < row.len().min(myedit_json::MAX_COLUMNS) {
            let i = cols.len();
            let name = names
                .get(i)
                .filter(|n| !n.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| format!("Columna {}", i + 1));
            cols.push(ColumnStats::new(name, 1_000_000));
        }
        let budget = (4_000_000 / cols.len().max(1)).max(10_000);
        for (i, c) in cols.iter_mut().enumerate() {
            c.distinct.cap = budget;
            c.add(&row.value(i, d), d.decimal_comma);
        }
        true
    })?;
    if !done {
        return Err(CsvError::cancelled());
    }
    Ok(cols)
}

/// Writes the statistics as a CSV table (one row per column).
pub fn write_stats(
    stats: &[ColumnStats],
    d: &CsvDialect,
    out: &mut dyn Write,
) -> std::io::Result<()> {
    let dc = d.decimal_comma;
    let header = [
        "columna",
        "valores",
        "vacías",
        "distintos",
        "numéricos",
        "mínimo",
        "máximo",
        "suma",
        "media",
    ];
    writeln!(out, "{}", crate::record::format_record(&header, d))?;
    for s in stats {
        let (dn, exact) = s.distinct();
        let distinct = if exact {
            dn.to_string()
        } else {
            format!("≈{dn}")
        };
        let (min, max, sum, avg) = if s.numeric() {
            (
                format_number(s.min_num, dc),
                format_number(s.max_num, dc),
                format_number(s.sum, dc),
                format_number(s.sum / s.numbers as f64, dc),
            )
        } else {
            (
                s.min_text.clone().unwrap_or_default(),
                s.max_text.clone().unwrap_or_default(),
                if s.numbers > 0 {
                    format_number(s.sum, dc)
                } else {
                    String::new()
                },
                if s.numbers > 0 {
                    format_number(s.sum / s.numbers as f64, dc)
                } else {
                    String::new()
                },
            )
        };
        let row = [
            s.name.clone(),
            s.count.to_string(),
            s.empty.to_string(),
            distinct,
            s.numbers.to_string(),
            min,
            max,
            sum,
            avg,
        ];
        writeln!(out, "{}", crate::record::format_record(&row, d))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use myedit_core::Document;

    #[test]
    fn stats_and_widths() {
        let t = "n,txt\n1,b\n2,a\n,a\n4.5,c\n";
        let mut doc = Document::from_text(t);
        let snap = doc.snapshot();
        let d = CsvDialect::default();
        let s = column_stats(&snap, &d, None, None).unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!((s[0].count, s[0].empty), (3, 1));
        assert!(s[0].numeric());
        assert_eq!(s[0].sum, 7.5);
        assert_eq!(s[1].distinct(), (3, true));
        let mut out = Vec::new();
        write_stats(&s, &d, &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("n,3,1,3,3,1,4.5,7.5,2.5"), "{out}");
        assert!(out.contains("txt,4,0,3,0,a,c,,"), "{out}");
        assert_eq!(sample_widths(&snap, &d, 40), vec![3, 3]);
    }

    #[test]
    fn distinct_estimate_beyond_cap() {
        let mut dd = Distinct::new(1000);
        for i in 0..50_000 {
            dd.add(&i.to_string());
        }
        let (n, exact) = dd.count();
        assert!(!exact);
        assert!((45_000..55_000).contains(&n), "{n}");
    }
}
