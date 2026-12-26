//! Parallel, streaming classification of every line of a snapshot: the
//! machinery of [`crate::FindAll`] (byte chunks scanned on all cores, an
//! ordered merger publishing results top-down while the scan runs) applied
//! to whole lines. A predicate decides each line; the result is a bit per
//! line, published in document order as [`LineChunk`]s.
//!
//! Used by the editor's line filter ("show only the lines that…"): memory is
//! one bit per line, and the visible part of a 37 M-line file is filtered
//! long before the scan reaches its end.
//!
//! Chunk ownership: chunk `k` owns the lines that *start* inside its byte
//! range, and reads up to [`MAX_SCAN_LINE`] bytes past its end so its last
//! lines are complete. Lines longer than that are judged on their first
//! [`MAX_SCAN_LINE`] bytes.

use std::collections::BTreeMap;

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crate::document::Snapshot;
use crate::search::{threads, window_bytes};
use crate::view::{Scratch, View};

/// Bytes of a line given to the predicate at most.
pub const MAX_SCAN_LINE: usize = 1 << 20;

const MIN_CHUNK: u64 = 1 << 20;
const MAX_CHUNK: u64 = 8 << 20;

/// Results for consecutive lines: bit `i` of `bits` is line `first + i`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineChunk {
    pub first: u64,
    pub lines: u64,
    pub bits: Vec<u64>,
}

impl LineChunk {
    pub fn get(&self, i: u64) -> bool {
        (self.bits[(i / 64) as usize] >> (i % 64)) & 1 == 1
    }

    /// Lines of the chunk with a set bit.
    pub fn count(&self) -> u64 {
        self.bits.iter().map(|w| u64::from(w.count_ones())).sum()
    }
}

struct Shared {
    ready: Mutex<Vec<LineChunk>>,
    cancel: AtomicBool,
    done: AtomicBool,
    scanned: AtomicU64,
    lines: AtomicU64,
    matched: AtomicU64,
}

/// Handle to a running line classification (see
/// [`Snapshot::classify_lines`]). Drop or [`cancel`](LineScan::cancel) to
/// stop it.
pub struct LineScan {
    shared: Arc<Shared>,
    total: u64,
    handle: Option<JoinHandle<()>>,
}

impl LineScan {
    /// Chunks published since the last call, in document order (each call
    /// continues where the previous one stopped).
    pub fn take(&self) -> Vec<LineChunk> {
        std::mem::take(&mut *self.shared.ready.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn is_finished(&self) -> bool {
        self.shared.done.load(Ordering::Acquire)
    }

    pub fn cancel(&self) {
        self.shared.cancel.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.shared.cancel.load(Ordering::Relaxed)
    }

    /// Fraction of the bytes scanned (any order).
    pub fn progress(&self) -> f32 {
        if self.total == 0 {
            1.0
        } else {
            (self.shared.scanned.load(Ordering::Relaxed) as f64 / self.total as f64).min(1.0) as f32
        }
    }

    /// Lines published so far and how many of them matched.
    pub fn published(&self) -> (u64, u64) {
        (
            self.shared.lines.load(Ordering::Relaxed),
            self.shared.matched.load(Ordering::Relaxed),
        )
    }

    /// Waits for the end and returns every chunk not taken yet.
    pub fn wait(mut self) -> Vec<LineChunk> {
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        self.take()
    }
}

impl Drop for LineScan {
    fn drop(&mut self) {
        self.cancel();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Whether `p` starts a line (`b` = bytes, `p` relative to them, with the
/// byte before `p` at `p - 1`).
fn starts_line(prev: Option<u8>, at: Option<u8>) -> bool {
    match prev {
        None | Some(b'\n') => true,
        Some(b'\r') => at != Some(b'\n'),
        _ => false,
    }
}

/// Classifies the lines starting in `cs..ce`. `None` if cancelled.
fn scan_chunk(
    view: &View,
    cs: u64,
    ce: u64,
    f: &(dyn Fn(&[u8]) -> bool + Sync),
    scratch: &mut Scratch,
    cancel: &AtomicBool,
) -> Option<(u64, Vec<u64>)> {
    let len = view.len();
    let ws = cs.saturating_sub(1);
    let we = (ce + MAX_SCAN_LINE as u64 + 1).min(len);
    let hay = window_bytes(view, ws..we, scratch);
    let base = (cs - ws) as usize;
    let end = (ce - ws) as usize;
    let mut bits = Vec::new();
    let mut n = 0u64;
    let prev = if cs == 0 { None } else { hay.first().copied() };
    let mut pos = if starts_line(prev, hay.get(base).copied()) {
        Some(base)
    } else {
        None
    };
    // First line start after `base` when `base` does not start one.
    let next_start = |from: usize| -> Option<usize> {
        let t = from + memchr::memchr2(b'\n', b'\r', hay.get(from..)?)?;
        if hay[t] == b'\r' && hay.get(t + 1) == Some(&b'\n') {
            Some(t + 2)
        } else {
            Some(t + 1)
        }
    };
    if pos.is_none() {
        pos = next_start(base);
    }
    while let Some(p) = pos.filter(|&p| p < end) {
        let lim = (p + MAX_SCAN_LINE).min(hay.len());
        let e = memchr::memchr2(b'\n', b'\r', &hay[p..lim]).map_or(lim, |i| p + i);
        if n.is_multiple_of(64) {
            bits.push(0);
            if n.is_multiple_of(64 * 1024) && cancel.load(Ordering::Relaxed) {
                return None;
            }
        }
        if f(&hay[p..e]) {
            *bits.last_mut().expect("pushed") |= 1 << (n % 64);
        }
        n += 1;
        pos = if e < lim {
            next_start(e)
        } else {
            next_start(lim)
        };
        // A line at the very end of the document after a terminator is
        // handled by the merger (it starts at `len`, owned by no chunk).
        if pos.is_some_and(|q| ws + q as u64 >= len) {
            break;
        }
    }
    Some((n, bits))
}

impl Snapshot {
    /// Classifies every line of the snapshot with `f` (given the line
    /// without its terminator, at most [`MAX_SCAN_LINE`] bytes) on all
    /// cores, publishing the results in document order while it runs.
    pub fn classify_lines<F>(&self, f: F) -> LineScan
    where
        F: Fn(&[u8]) -> bool + Send + Sync + 'static,
    {
        self.classify_lines_with(f, None)
    }

    pub(crate) fn classify_lines_with<F>(&self, f: F, chunk: Option<u64>) -> LineScan
    where
        F: Fn(&[u8]) -> bool + Send + Sync + 'static,
    {
        let shared = Arc::new(Shared {
            ready: Mutex::new(Vec::new()),
            cancel: AtomicBool::new(false),
            done: AtomicBool::new(false),
            scanned: AtomicU64::new(0),
            lines: AtomicU64::new(0),
            matched: AtomicU64::new(0),
        });
        let snap = self.clone();
        let sh = Arc::clone(&shared);
        let total = self.len();
        let run = move || {
            run(&snap, &f, chunk, &sh);
            sh.done.store(true, Ordering::Release);
        };
        let handle = match thread::Builder::new()
            .name("myedit-line-scan".into())
            .spawn(run)
        {
            Ok(h) => Some(h),
            Err(_) => {
                shared.done.store(true, Ordering::Release);
                None
            }
        };
        LineScan {
            shared,
            total,
            handle,
        }
    }
}

fn publish(sh: &Shared, c: LineChunk) {
    sh.lines.fetch_add(c.lines, Ordering::Relaxed);
    sh.matched.fetch_add(c.count(), Ordering::Relaxed);
    sh.ready.lock().unwrap_or_else(|e| e.into_inner()).push(c);
}

fn run(snap: &Snapshot, f: &(dyn Fn(&[u8]) -> bool + Sync), chunk: Option<u64>, sh: &Shared) {
    let view = snap.view();
    let len = view.len();
    let nthreads = threads();
    let chunk = chunk
        .unwrap_or_else(|| (len / (nthreads as u64 * 16)).clamp(MIN_CHUNK, MAX_CHUNK))
        .max(1);
    let nchunks = len.div_ceil(chunk) as usize;
    let next = AtomicUsize::new(0);
    let (tx, rx) = mpsc::channel::<(usize, u64, Vec<u64>)>();
    let mut line = 0u64;
    let complete = thread::scope(|s| {
        for _ in 0..nthreads.clamp(1, nchunks.max(1)) {
            let tx = tx.clone();
            let (next, view) = (&next, &view);
            s.spawn(move || {
                let mut scratch = Scratch::new();
                loop {
                    if sh.cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    if idx >= nchunks {
                        break;
                    }
                    let cs = idx as u64 * chunk;
                    let ce = (cs + chunk).min(len);
                    let Some((n, bits)) = scan_chunk(view, cs, ce, f, &mut scratch, &sh.cancel)
                    else {
                        break;
                    };
                    sh.scanned.fetch_add(ce - cs, Ordering::Relaxed);
                    if tx.send((idx, n, bits)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        // Ordered merge: publish chunk `want` as soon as it is in.
        let mut pending: BTreeMap<usize, (u64, Vec<u64>)> = BTreeMap::new();
        let mut want = 0usize;
        for (idx, n, bits) in rx {
            pending.insert(idx, (n, bits));
            while let Some((n, bits)) = pending.remove(&want) {
                if n > 0 {
                    publish(
                        sh,
                        LineChunk {
                            first: line,
                            lines: n,
                            bits,
                        },
                    );
                }
                line += n;
                want += 1;
            }
        }
        want == nchunks
    });
    if !complete || sh.cancel.load(Ordering::Relaxed) {
        return;
    }
    // The empty last line after a final terminator (or of an empty text).
    let last = if len == 0 {
        None
    } else {
        view.byte_at(len - 1)
    };
    if len == 0 || matches!(last, Some(b'\n' | b'\r')) {
        publish(
            sh,
            LineChunk {
                first: line,
                lines: 1,
                bits: vec![u64::from(f(b""))],
            },
        );
    }
}

/// Lines of `range` (line numbers) set in `chunks`, for tests.
#[cfg(test)]
fn set_lines(chunks: &[LineChunk], range: std::ops::Range<u64>) -> Vec<u64> {
    let mut out = Vec::new();
    for c in chunks {
        for i in 0..c.lines {
            let l = c.first + i;
            if range.contains(&l) && c.get(i) {
                out.push(l);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Document;

    fn classify(text: &str, chunk: u64, f: fn(&[u8]) -> bool) -> (u64, Vec<u64>) {
        let mut doc = Document::from_text(text);
        let snap = doc.snapshot();
        let chunks = snap.classify_lines_with(f, Some(chunk)).wait();
        let mut next = 0;
        for c in &chunks {
            assert_eq!(c.first, next, "chunks are contiguous");
            next += c.lines;
        }
        (next, set_lines(&chunks, 0..u64::MAX))
    }

    #[test]
    fn every_line_once_in_order_for_any_chunk_size() {
        let texts = [
            "",
            "a",
            "a\n",
            "uno\ndos\r\ntres\rcuatro\n\nseis",
            "x\r\n\r\n\r\ny\r",
            "\n\n\n",
            "abc\r\ndef\r\nghi",
        ];
        for t in texts {
            let doc = Document::from_text(t);
            let want_lines = doc.line_count().known;
            let want: Vec<u64> = (0..want_lines)
                .filter(|&l| {
                    doc.line(l)
                        .is_some_and(|s| s.contains(['a', 'e', 'y', 's']))
                })
                .collect();
            for chunk in [1, 2, 3, 5, 7, 64, 1 << 20] {
                let (n, got) = classify(t, chunk, |l| {
                    l.iter().any(|b| matches!(b, b'a' | b'e' | b'y' | b's'))
                });
                assert_eq!(n, want_lines, "{t:?} chunk {chunk}");
                assert_eq!(got, want, "{t:?} chunk {chunk}");
            }
        }
    }

    #[test]
    fn big_text_streams_and_counts() {
        let mut s = String::new();
        for i in 0..20_000 {
            s.push_str(&format!(
                "linea {i} {}\n",
                if i % 3 == 0 { "ok" } else { "no" }
            ));
        }
        let (n, got) = classify(&s, 4096, |l| l.ends_with(b"ok"));
        assert_eq!(n, 20_001);
        assert_eq!(got.len(), 6667);
        assert!(got.iter().all(|l| l % 3 == 0));
    }
}

impl Snapshot {
    /// The lines `keep` selects (by line number), with their terminators,
    /// in document order: one sequential pass in bulk windows. `None` if
    /// cancelled.
    pub fn extract_lines(
        &self,
        keep: &dyn Fn(u64) -> bool,
        cancel: Option<&AtomicBool>,
        progress: Option<&AtomicU64>,
    ) -> Option<Vec<u8>> {
        let view = self.view();
        let len = view.len();
        let mut out = Vec::new();
        let mut scratch = Scratch::new();
        let mut pos = 0u64;
        let mut line = 0u64;
        let mut want = crate::search::WINDOW;
        while pos < len {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return None;
            }
            // One byte more to tell CRLF from a lone CR at the window end.
            let we = (pos + want + 1).min(len);
            let hay = window_bytes(&view, pos..we, &mut scratch);
            let limit = if we == len { hay.len() } else { hay.len() - 1 };
            let mut at = 0usize;
            let mut progressed = false;
            while at < limit || (we == len && at < hay.len()) {
                let e = match memchr::memchr2(b'\n', b'\r', &hay[at..]) {
                    Some(i) => {
                        let t = at + i;
                        if t >= limit && we < len {
                            break;
                        }
                        if hay[t] == b'\r' && hay.get(t + 1) == Some(&b'\n') {
                            t + 2
                        } else {
                            t + 1
                        }
                    }
                    None if we == len => hay.len(),
                    None => break,
                };
                if keep(line) {
                    out.extend_from_slice(&hay[at..e]);
                }
                line += 1;
                at = e;
                progressed = true;
            }
            if !progressed {
                want = want.saturating_mul(2);
                continue;
            }
            pos += at as u64;
            want = crate::search::WINDOW;
            if let Some(p) = progress {
                p.store(pos, Ordering::Relaxed);
            }
        }
        Some(out)
    }
}

#[cfg(test)]
mod extract_tests {
    use crate::Document;

    #[test]
    fn extracts_selected_lines_with_terminators() {
        let mut doc = Document::from_text("a\r\nb\nc\rd\n");
        let snap = doc.snapshot();
        let got = snap.extract_lines(&|l| l % 2 == 0, None, None).unwrap();
        assert_eq!(got, b"a\r\nc\r");
        let got = snap.extract_lines(&|l| l >= 3, None, None).unwrap();
        assert_eq!(got, b"d\n");
        let mut doc = Document::from_text("x\ny");
        let got = doc.snapshot().extract_lines(&|_| true, None, None).unwrap();
        assert_eq!(got, b"x\ny");
    }
}
