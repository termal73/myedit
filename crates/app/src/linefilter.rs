//! Line filter ("Filtro"): show only the lines that match (or do not
//! match) one or several conditions, optionally on one CSV column, with
//! context lines around each match.
//!
//! The filter runs in the background on a snapshot with
//! [`Snapshot::classify_lines`] (all cores, results in document order), so
//! a 37 M-line file shows its first filtered lines at once and the view
//! fills in while the scan continues; it can be cancelled at any time. The
//! result is one bit per line ([`LineSet`]).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;

use myedit_core::{Document, LineScan, Matcher, SearchQuery, Snapshot};
use myedit_json::{split_row, CsvDialect};

use crate::projection::LineSet;

/// How the conditions of an advanced filter combine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Combine {
    #[default]
    And,
    Or,
}

/// One condition: the line (or one CSV column) contains `text`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Condition {
    pub text: String,
    pub match_case: bool,
    pub regex: bool,
    pub whole_word: bool,
    /// "No contiene".
    pub negate: bool,
    /// CSV column (0-based); `None` is the whole line.
    pub column: Option<usize>,
}

/// What the filter bar asks for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilterSpec {
    pub conds: Vec<Condition>,
    pub combine: Combine,
    /// Show the lines that do NOT pass.
    pub invert: bool,
    /// Context lines shown before / after each matching line.
    pub before: u32,
    pub after: u32,
}

struct Compiled {
    m: Matcher,
    negate: bool,
    column: Option<usize>,
}

impl FilterSpec {
    /// The conditions with text.
    fn active(&self) -> impl Iterator<Item = &Condition> {
        self.conds.iter().filter(|c| !c.text.is_empty())
    }

    pub fn is_empty(&self) -> bool {
        self.active().next().is_none()
    }

    /// Short Spanish description for the status bar.
    pub fn describe(&self) -> String {
        let parts: Vec<String> = self
            .active()
            .map(|c| {
                let col = c
                    .column
                    .map_or(String::new(), |k| format!("col. {} ", k + 1));
                let not = if c.negate { "no " } else { "" };
                format!("{col}{not}«{}»", c.text)
            })
            .collect();
        let sep = match self.combine {
            Combine::And => " y ",
            Combine::Or => " o ",
        };
        let mut s = parts.join(sep);
        if self.invert {
            s = format!("excluir {s}");
        }
        s
    }

    /// The line predicate (Spanish error for an invalid regex).
    pub fn predicate(
        &self,
        csv: Option<CsvDialect>,
    ) -> Result<impl Fn(&[u8]) -> bool + Send + Sync + 'static, String> {
        let mut cs = Vec::new();
        for c in self.active() {
            let q = if c.regex {
                SearchQuery::regex(c.text.clone())
            } else {
                SearchQuery::plain(c.text.clone())
            };
            let q = if c.match_case {
                q
            } else {
                q.case_insensitive()
            };
            let q = if c.whole_word { q.whole_word() } else { q };
            let m = q
                .compile()
                .map_err(|e| format!("Condición «{}»: {e}", c.text))?;
            cs.push(Compiled {
                m,
                negate: c.negate,
                column: c.column,
            });
        }
        if cs.is_empty() {
            return Err("Escribe el texto del filtro".into());
        }
        if cs.iter().any(|c| c.column.is_some()) && csv.is_none() {
            return Err("El filtro por columna necesita un archivo CSV o TSV".into());
        }
        let (and, invert) = (self.combine == Combine::And, self.invert);
        let dialect = csv.unwrap_or_default();
        Ok(move |line: &[u8]| {
            let mut fields: Option<Vec<String>> = None;
            let mut eval = |c: &Compiled| -> bool {
                let hit = match c.column {
                    None => c.m.find_in(line, 0).is_some(),
                    Some(k) => {
                        let f = fields.get_or_insert_with(|| split_row(line, &dialect));
                        f.get(k)
                            .is_some_and(|v| c.m.find_in(v.as_bytes(), 0).is_some())
                    }
                };
                hit != c.negate
            };
            let r = if and {
                cs.iter().all(&mut eval)
            } else {
                cs.iter().any(&mut eval)
            };
            r != invert
        })
    }
}

/// A running (or finished) filter: the raw matches stream into `visible`
/// with the context lines added.
pub struct FilterJob {
    pub spec: FilterSpec,
    scan: Option<LineScan>,
    /// Visible lines so far (matches plus context).
    pub visible: LineSet,
    matched: u64,
    /// Lines after the last match still to show as context.
    carry_until: u64,
    pub done: bool,
}

impl FilterJob {
    pub fn start(
        doc: &mut Document,
        spec: FilterSpec,
        csv: Option<CsvDialect>,
    ) -> Result<FilterJob, String> {
        let f = spec.predicate(csv)?;
        let snap = doc.snapshot();
        Ok(FilterJob::run(snap, spec, f))
    }

    fn run(
        snap: Snapshot,
        spec: FilterSpec,
        f: impl Fn(&[u8]) -> bool + Send + Sync + 'static,
    ) -> FilterJob {
        FilterJob {
            scan: Some(snap.classify_lines(f)),
            spec,
            visible: LineSet::default(),
            matched: 0,
            carry_until: 0,
            done: false,
        }
    }

    pub fn cancel(&mut self) {
        if let Some(s) = self.scan.take() {
            s.cancel();
        }
        self.done = true;
    }

    pub fn progress(&self) -> f32 {
        self.scan.as_ref().map_or(1.0, |s| s.progress())
    }

    /// Matching lines found so far (without context).
    pub fn matched(&self) -> u64 {
        self.matched
    }

    /// Integrates new results; true if `visible` grew.
    pub fn poll(&mut self) -> bool {
        let Some(scan) = &self.scan else {
            return false;
        };
        let finished = scan.is_finished();
        let chunks = scan.take();
        let grew = !chunks.is_empty();
        for c in chunks {
            self.matched += c.count();
            self.append(&c.bits, c.lines);
        }
        if finished {
            let cancelled = self.scan.as_ref().is_some_and(|s| s.is_cancelled());
            self.scan = None;
            self.done = true;
            return grew || !cancelled;
        }
        grew
    }

    /// Appends `n` lines of raw results, adding the context lines.
    fn append(&mut self, bits: &[u64], n: u64) {
        let (before, after) = (u64::from(self.spec.before), u64::from(self.spec.after));
        let first = self.visible.len();
        if before == 0 && after == 0 {
            self.visible.append_bits(bits, n);
            return;
        }
        let mut out = bits.to_vec();
        let set = |out: &mut Vec<u64>, i: u64| out[(i / 64) as usize] |= 1 << (i % 64);
        // Context after matches of the previous chunk.
        let carry = self.carry_until.saturating_sub(first).min(n);
        for i in 0..carry {
            set(&mut out, i);
        }
        let mut back: Option<std::ops::Range<u64>> = None;
        for (w, &word) in bits.iter().enumerate() {
            let mut x = word;
            while x != 0 {
                let i = w as u64 * 64 + u64::from(x.trailing_zeros());
                x &= x - 1;
                if i >= n {
                    break;
                }
                let lo = i.saturating_sub(before);
                for j in lo..i {
                    set(&mut out, j);
                }
                if i < before {
                    // Lines of earlier chunks.
                    let s = (first + i).saturating_sub(before);
                    back = Some(back.map_or(s..first, |b| b.start.min(s)..first));
                }
                let hi = (i + after + 1).min(n);
                for j in i + 1..hi {
                    set(&mut out, j);
                }
                self.carry_until = self.carry_until.max(first + i + after + 1);
            }
        }
        if let Some(b) = back {
            self.visible.set_range(b, true);
        }
        self.visible.append_bits(&out, n);
    }
}

/// Extraction of lines (filtered or bookmarked) in the background.
pub struct ExtractJob {
    pub what: &'static str,
    pub to_clipboard: bool,
    total: u64,
    progress: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Option<Vec<u8>>>,
}

impl ExtractJob {
    pub fn spawn(
        ctx: &eframe::egui::Context,
        snap: Snapshot,
        keep: impl Fn(u64) -> bool + Send + 'static,
        what: &'static str,
        to_clipboard: bool,
    ) -> ExtractJob {
        let progress = Arc::new(AtomicU64::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let (p, c, ctx) = (Arc::clone(&progress), Arc::clone(&cancel), ctx.clone());
        let total = snap.len();
        thread::spawn(move || {
            let r = snap.extract_lines(&keep, Some(&c), Some(&p));
            let _ = tx.send(r);
            ctx.request_repaint();
        });
        ExtractJob {
            what,
            to_clipboard,
            total,
            progress,
            cancel,
            rx,
        }
    }

    pub fn progress(&self) -> f32 {
        if self.total == 0 {
            1.0
        } else {
            (self.progress.load(Ordering::Relaxed) as f64 / self.total as f64) as f32
        }
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// `Some(None)` when cancelled.
    pub fn poll(&self) -> Option<Option<Vec<u8>>> {
        self.rx.try_recv().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cond(t: &str) -> Condition {
        Condition {
            text: t.into(),
            ..Condition::default()
        }
    }

    fn run(text: &str, spec: FilterSpec, csv: Option<CsvDialect>) -> Vec<u64> {
        let mut doc = Document::from_text(text);
        let mut job = FilterJob::start(&mut doc, spec, csv).unwrap();
        while !job.done {
            job.poll();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(job.visible.len(), doc.line_count().known);
        (0..job.visible.len())
            .filter(|&l| job.visible.get(l))
            .collect()
    }

    #[test]
    fn simple_invert_and_context() {
        let t = "uno\nERROR a\ndos\ntres\nerror b\ncuatro\n";
        let spec = FilterSpec {
            conds: vec![cond("error")],
            ..FilterSpec::default()
        };
        assert_eq!(run(t, spec.clone(), None), vec![1, 4]);
        let mut cs = spec.clone();
        cs.conds[0].match_case = true;
        assert_eq!(run(t, cs, None), vec![4]);
        let mut inv = spec.clone();
        inv.invert = true;
        assert_eq!(run(t, inv, None), vec![0, 2, 3, 5, 6]);
        let mut ctx = spec.clone();
        ctx.before = 1;
        ctx.after = 1;
        assert_eq!(run(t, ctx, None), vec![0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn and_or_regex_and_columns() {
        let t = "id,nombre,ciudad\n1,Ana,Madrid\n2,Luis,Bilbao\n3,Madrid,Soria\n";
        let csv = Some(CsvDialect::default());
        let mut c = cond("madrid");
        c.column = Some(2);
        let spec = FilterSpec {
            conds: vec![c.clone()],
            ..FilterSpec::default()
        };
        assert_eq!(run(t, spec, csv), vec![1]);
        let mut r = cond("^[12],");
        r.regex = true;
        let spec = FilterSpec {
            conds: vec![cond("madrid"), r.clone()],
            combine: Combine::And,
            ..FilterSpec::default()
        };
        assert_eq!(run(t, spec, None), vec![1]);
        let spec = FilterSpec {
            conds: vec![cond("soria"), r],
            combine: Combine::Or,
            ..FilterSpec::default()
        };
        assert_eq!(run(t, spec, None), vec![1, 2, 3]);
        let mut n = cond("a");
        n.negate = true;
        let spec = FilterSpec {
            conds: vec![n],
            ..FilterSpec::default()
        };
        assert_eq!(run(t, spec, None), vec![4]);
        let mut bad = FilterSpec {
            conds: vec![c],
            ..FilterSpec::default()
        };
        assert!(bad.predicate(None).is_err());
        bad.conds = vec![Condition {
            text: "(".into(),
            regex: true,
            ..Condition::default()
        }];
        assert!(bad.predicate(None).is_err());
    }

    /// A big synthetic file: the streaming filter's time and memory.
    #[test]
    fn big_synthetic_filter() {
        let n = 400_000u64;
        let mut s = String::with_capacity(n as usize * 24);
        for i in 0..n {
            s.push_str(&format!(
                "{i:08} {}\n",
                if i % 10 == 0 { "MATCH" } else { "x" }
            ));
        }
        let mut doc = Document::from_text(&s);
        let spec = FilterSpec {
            conds: vec![cond("match")],
            after: 1,
            ..FilterSpec::default()
        };
        let t = std::time::Instant::now();
        let mut job = FilterJob::start(&mut doc, spec, None).unwrap();
        let mut polls = 0;
        while !job.done {
            job.poll();
            polls += 1;
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let el = t.elapsed();
        assert_eq!(job.matched(), n / 10);
        assert_eq!(job.visible.ones(), n / 10 * 2);
        let mem = job.visible.memory_bytes();
        eprintln!(
            "filter of {n} lines ({} MB): {el:?}, {polls} polls, {mem} bytes",
            s.len() >> 20
        );
        assert!(mem < (n as usize / 8) * 2 + 65536);
    }
}
