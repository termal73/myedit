//! Background CSV syntax check: rows with a different number of columns,
//! stray quotes, text after a closing quote and unterminated quotes. The
//! same pass records *checkpoints* (offsets known to start a record, about
//! every [`CHECKPOINT_EVERY`] bytes) so a view can find where the record
//! containing any line starts, even with line breaks inside quotes.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use myedit_core::Snapshot;
use myedit_json::CsvDialect;

use crate::record::{for_each_record, split_fields, FieldSpan};

/// Spacing of the record-start checkpoints.
pub const CHECKPOINT_EVERY: u64 = 1 << 20;
/// Problems kept for the list (all are counted).
pub const MAX_PROBLEMS: usize = 100_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProblemKind {
    /// The row has `found` columns, `expected` expected.
    Columns { found: usize, expected: usize },
    /// A quote inside an unquoted field.
    StrayQuote,
    /// Text between a closing quote and the delimiter.
    TextAfterQuote,
    /// A quoted field not closed (the record was cut).
    Unterminated,
}

impl ProblemKind {
    pub fn describe(&self) -> String {
        match self {
            ProblemKind::Columns { found, expected } => {
                format!("{found} columnas (se esperaban {expected})")
            }
            ProblemKind::StrayQuote => "comilla dentro de un campo sin comillas".into(),
            ProblemKind::TextAfterQuote => "texto después de la comilla de cierre".into(),
            ProblemKind::Unterminated => "comillas sin cerrar".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    /// Document offset of the record (or of the bad quote).
    pub offset: u64,
    /// 0-based record number.
    pub record: u64,
    pub kind: ProblemKind,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub problems: Vec<Problem>,
    pub total: u64,
    pub records: u64,
    /// Columns expected (header, or the first record).
    pub expected: usize,
    pub max_columns: usize,
    /// Records spanning several lines.
    pub multiline: u64,
    /// Offsets that start a record, increasing.
    pub checkpoints: Vec<u64>,
    pub done: bool,
    pub cancelled: bool,
}

impl Report {
    /// Largest checkpoint at or before `off`.
    pub fn checkpoint_before(&self, off: u64) -> u64 {
        match self.checkpoints.binary_search(&off) {
            Ok(i) => self.checkpoints[i],
            Err(0) => 0,
            Err(i) => self.checkpoints[i - 1],
        }
    }
}

/// Validates synchronously (the job's body).
pub fn validate(
    snap: &Snapshot,
    d: &CsvDialect,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
    shared: Option<&Mutex<Report>>,
) -> Report {
    let mut rep = Report {
        checkpoints: vec![0],
        ..Report::default()
    };
    let mut spans: Vec<FieldSpan> = Vec::new();
    let mut last_cp = 0u64;
    let mut since_publish = 0u32;
    fn problem(rep: &mut Report, p: Problem) {
        rep.total += 1;
        if rep.problems.len() < MAX_PROBLEMS {
            rep.problems.push(p);
        }
    }
    let finished = for_each_record(snap, 0..snap.len(), d, cancel, progress, |r| {
        rep.records = r.index + 1;
        if r.start >= last_cp + CHECKPOINT_EVERY {
            rep.checkpoints.push(r.start);
            last_cp = r.start;
        }
        if r.lines > 1 {
            rep.multiline += 1;
        }
        if r.bytes.is_empty() {
            return true;
        }
        let iss = split_fields(r.bytes, d, &mut spans);
        let n = spans.len();
        rep.max_columns = rep.max_columns.max(n);
        let unterminated = r.cut || iss.unterminated.is_some();
        if rep.expected == 0 {
            rep.expected = n;
        } else if !unterminated && n != rep.expected {
            let expected = rep.expected;
            problem(
                &mut rep,
                Problem {
                    offset: r.start,
                    record: r.index,
                    kind: ProblemKind::Columns { found: n, expected },
                },
            );
        }
        if unterminated {
            problem(
                &mut rep,
                Problem {
                    offset: r.start + iss.unterminated.unwrap_or(0) as u64,
                    record: r.index,
                    kind: ProblemKind::Unterminated,
                },
            );
        } else if let Some(i) = iss.after_close {
            problem(
                &mut rep,
                Problem {
                    offset: r.start + i as u64,
                    record: r.index,
                    kind: ProblemKind::TextAfterQuote,
                },
            );
        } else if let Some(i) = iss.stray {
            problem(
                &mut rep,
                Problem {
                    offset: r.start + i as u64,
                    record: r.index,
                    kind: ProblemKind::StrayQuote,
                },
            );
        }
        since_publish += 1;
        if since_publish >= 50_000 {
            since_publish = 0;
            if let Some(s) = shared {
                if let Ok(mut g) = s.lock() {
                    g.total = rep.total;
                    g.records = rep.records;
                    g.expected = rep.expected;
                    let have = g.problems.len();
                    g.problems.extend(rep.problems[have..].iter().cloned());
                }
            }
        }
        true
    });
    rep.cancelled = !matches!(finished, Ok(true));
    rep.done = true;
    rep
}

/// A validation running in a worker thread.
pub struct ValidationJob {
    pub version: u64,
    pub dialect: CsvDialect,
    shared: Arc<Mutex<Report>>,
    cancel: Arc<AtomicBool>,
    progress: Arc<AtomicU64>,
    total: u64,
}

impl ValidationJob {
    pub fn spawn(
        snap: Snapshot,
        d: CsvDialect,
        notify: impl Fn() + Send + 'static,
    ) -> ValidationJob {
        let shared = Arc::new(Mutex::new(Report::default()));
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicU64::new(0));
        let (s, c, p) = (
            Arc::clone(&shared),
            Arc::clone(&cancel),
            Arc::clone(&progress),
        );
        let version = snap.version();
        let total = snap.len();
        thread::spawn(move || {
            let rep = validate(&snap, &d, Some(&c), Some(&p), Some(&s));
            if let Ok(mut g) = s.lock() {
                *g = rep;
            }
            notify();
        });
        ValidationJob {
            version,
            dialect: d,
            shared,
            cancel,
            progress,
            total,
        }
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn progress(&self) -> f32 {
        if self.total == 0 {
            1.0
        } else {
            self.progress.load(Ordering::Relaxed) as f32 / self.total as f32
        }
    }

    /// The report so far (complete once `done`).
    pub fn report(&self) -> Report {
        self.shared.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn is_done(&self) -> bool {
        self.shared.lock().map(|g| g.done).unwrap_or(true)
    }

    /// Runs `f` on the report without copying it.
    pub fn with<R>(&self, f: impl FnOnce(&Report) -> R) -> Option<R> {
        self.shared.lock().ok().map(|g| f(&g))
    }
}

impl Drop for ValidationJob {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use myedit_core::Document;

    #[test]
    fn finds_problems_and_checkpoints() {
        let t = "a,b,c\n1,2,3\n4,5\n\"x\"y,2,3\nq\"r,1,2\n\"open,1,2\n";
        let mut doc = Document::from_text(t);
        let snap = doc.snapshot();
        let r = validate(&snap, &CsvDialect::default(), None, None, None);
        let kinds: Vec<_> = r
            .problems
            .iter()
            .map(|p| (p.record, p.kind.clone()))
            .collect();
        assert_eq!(
            kinds,
            vec![
                (
                    2,
                    ProblemKind::Columns {
                        found: 2,
                        expected: 3
                    }
                ),
                (3, ProblemKind::TextAfterQuote),
                (4, ProblemKind::StrayQuote),
                (5, ProblemKind::Unterminated),
            ]
        );
        assert!(r.done && !r.cancelled);
        assert_eq!(r.checkpoint_before(100), 0);
    }

    #[test]
    fn checkpoints_skip_quoted_line_breaks() {
        let mut t = String::new();
        for i in 0..60_000 {
            t.push_str(&format!("{i},\"multi\nline {i}\",x\n"));
        }
        let mut doc = Document::from_text(&t);
        let snap = doc.snapshot();
        let r = validate(&snap, &CsvDialect::default(), None, None, None);
        assert_eq!(r.total, 0);
        assert_eq!(r.multiline, 60_000);
        assert!(r.checkpoints.len() > 1);
        for &c in &r.checkpoints {
            let head = snap.bytes(c..c + 12);
            assert!(
                head[0].is_ascii_digit(),
                "{:?}",
                String::from_utf8_lossy(&head)
            );
        }
    }
}
