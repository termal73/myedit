//! "Estadísticas": most frequent lines and words, longest and shortest
//! lines, computed in the background in one sequential pass over a
//! snapshot with bounded memory.
//!
//! Frequent strings use a bounded counter: at most [`MAX_KEYS`] distinct
//! keys are tracked; when that is exceeded the rarer half is dropped and
//! the result is marked approximate (a count may then be low by at most
//! [`TopCounter::floor`]). Longest / shortest lines keep a top-N heap.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;

use myedit_core::Snapshot;

/// Distinct keys tracked per counter.
pub const MAX_KEYS: usize = 100_000;
/// Entries listed per table.
pub const TOP_N: usize = 50;
/// Bytes of a line used as its key.
const LINE_KEY: usize = 200;
/// Bytes of a word used as its key.
const WORD_KEY: usize = 64;

/// Counts keys with bounded memory.
pub struct TopCounter {
    map: HashMap<Box<[u8]>, u64>,
    cap: usize,
    /// Highest count dropped by pruning (0: exact).
    pub floor: u64,
}

impl TopCounter {
    pub fn new(cap: usize) -> TopCounter {
        TopCounter {
            map: HashMap::new(),
            cap: cap.max(2),
            floor: 0,
        }
    }

    pub fn add(&mut self, key: &[u8]) {
        if let Some(c) = self.map.get_mut(key) {
            *c += 1;
            return;
        }
        self.map.insert(key.into(), 1);
        if self.map.len() > self.cap {
            self.prune();
        }
    }

    /// Drops the rarer half of the keys.
    fn prune(&mut self) {
        let mut counts: Vec<u64> = self.map.values().copied().collect();
        let k = counts.len() / 2;
        let (_, &mut t, _) = counts.select_nth_unstable(k);
        self.map.retain(|_, c| *c > t);
        self.floor = self.floor.max(t);
        if self.map.len() > self.cap / 2 {
            // Many equal counts: keep an arbitrary half of them.
            let mut n = self.map.len() - self.cap / 2;
            self.map.retain(|_, _| {
                if n > 0 {
                    n -= 1;
                    false
                } else {
                    true
                }
            });
        }
    }

    /// The `n` most frequent keys, most frequent first.
    pub fn top(&self, n: usize) -> Vec<(String, u64)> {
        let mut v: Vec<(&[u8], u64)> = self.map.iter().map(|(k, &c)| (&k[..], c)).collect();
        v.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        v.into_iter()
            .take(n)
            .map(|(k, c)| (String::from_utf8_lossy(k).into_owned(), c))
            .collect()
    }
}

/// The statistics of a document.
#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub lines: u64,
    pub empty_lines: u64,
    /// `(line, characters)`, longest first.
    pub longest: Vec<(u64, u64)>,
    /// `(line, characters)` of non-empty lines, shortest first.
    pub shortest: Vec<(u64, u64)>,
    pub top_lines: Vec<(String, u64)>,
    pub top_words: Vec<(String, u64)>,
    /// Counts may be low by at most this much (0: exact).
    pub lines_floor: u64,
    pub words_floor: u64,
}

fn chars(b: &[u8]) -> u64 {
    b.iter().filter(|&&c| (c & 0xC0) != 0x80).count() as u64
}

fn is_word_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
}

/// Builds the statistics line by line.
pub struct StatsBuilder {
    st: Stats,
    long: BinaryHeap<Reverse<(u64, Reverse<u64>)>>,
    short: BinaryHeap<(u64, u64)>,
    lines: TopCounter,
    words: TopCounter,
}

impl Default for StatsBuilder {
    fn default() -> Self {
        StatsBuilder {
            st: Stats::default(),
            long: BinaryHeap::new(),
            short: BinaryHeap::new(),
            lines: TopCounter::new(MAX_KEYS),
            words: TopCounter::new(MAX_KEYS),
        }
    }
}

impl StatsBuilder {
    /// Feeds the next line (without terminator).
    pub fn push(&mut self, line: &[u8]) {
        let n = self.st.lines;
        self.st.lines += 1;
        let len = chars(line);
        if line.iter().all(|c| c.is_ascii_whitespace()) {
            self.st.empty_lines += 1;
        } else {
            self.lines.add(&line[..line.len().min(LINE_KEY)]);
            self.short.push((len, n));
            if self.short.len() > TOP_N {
                self.short.pop();
            }
        }
        self.long.push(Reverse((len, Reverse(n))));
        if self.long.len() > TOP_N {
            self.long.pop();
        }
        let mut i = 0;
        while i < line.len() {
            if !is_word_byte(line[i]) {
                i += 1;
                continue;
            }
            let s = i;
            while i < line.len() && is_word_byte(line[i]) {
                i += 1;
            }
            self.words.add(&line[s..i.min(s + WORD_KEY)]);
        }
    }

    pub fn finish(mut self) -> Stats {
        let mut long: Vec<(u64, u64)> = self
            .long
            .into_iter()
            .map(|Reverse((l, Reverse(n)))| (n, l))
            .collect();
        long.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let mut short: Vec<(u64, u64)> = self.short.into_iter().map(|(l, n)| (n, l)).collect();
        short.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
        self.st.longest = long;
        self.st.shortest = short;
        self.st.top_lines = self.lines.top(TOP_N);
        self.st.top_words = self.words.top(TOP_N);
        self.st.lines_floor = self.lines.floor;
        self.st.words_floor = self.words.floor;
        self.st
    }
}

/// A running statistics pass.
pub struct StatsJob {
    pub tab: u64,
    pub version: u64,
    total: u64,
    progress: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Option<Stats>>,
}

impl StatsJob {
    pub fn spawn(ctx: &eframe::egui::Context, tab: u64, snap: Snapshot) -> StatsJob {
        let progress = Arc::new(AtomicU64::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let (p, c, ctx) = (Arc::clone(&progress), Arc::clone(&cancel), ctx.clone());
        let (total, version) = (snap.len(), snap.version());
        thread::spawn(move || {
            let mut b = StatsBuilder::default();
            let ok = snap.for_each_line(0..snap.len(), Some(&c), Some(&p), |_, l| {
                let body = l.strip_suffix(b"\n").unwrap_or(l);
                b.push(body.strip_suffix(b"\r").unwrap_or(body));
                true
            });
            if ok
                && (snap.is_empty()
                    || matches!(snap.bytes(snap.len() - 1..snap.len()).last(), Some(b'\n')))
            {
                b.push(b"");
            }
            let _ = tx.send(ok.then(|| b.finish()));
            ctx.request_repaint();
        });
        StatsJob {
            tab,
            version,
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
    pub fn poll(&self) -> Option<Option<Stats>> {
        self.rx.try_recv().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_lengths_and_words() {
        let mut b = StatsBuilder::default();
        for l in [
            "uno dos",
            "",
            "uno dos",
            "añadido largo de verdad",
            "x",
            "uno",
        ] {
            b.push(l.as_bytes());
        }
        let s = b.finish();
        assert_eq!(s.lines, 6);
        assert_eq!(s.empty_lines, 1);
        assert_eq!(s.longest[0], (3, 23));
        assert_eq!(s.shortest[0], (4, 1));
        assert_eq!(s.top_lines[0], ("uno dos".into(), 2));
        assert_eq!(s.top_words[0], ("uno".into(), 3));
        assert_eq!(s.lines_floor, 0);
    }

    #[test]
    fn bounded_counter_keeps_the_heavy_hitters() {
        let mut c = TopCounter::new(1000);
        for i in 0..200_000u64 {
            c.add(format!("raro{i}").as_bytes());
            if i % 10 == 0 {
                c.add(b"frecuente");
            }
        }
        assert!(c.map.len() <= 1001);
        let top = c.top(1);
        assert_eq!(top[0].0, "frecuente");
        assert!(top[0].1 + c.floor >= 20_000);
        assert!(c.floor > 0);
    }

    #[test]
    fn background_pass_on_a_snapshot() {
        let mut doc = myedit_core::Document::from_text(&"a\nbb\na\n".repeat(1000));
        let ctx = eframe::egui::Context::default();
        let job = StatsJob::spawn(&ctx, 1, doc.snapshot());
        let s = loop {
            if let Some(r) = job.poll() {
                break r.unwrap();
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        };
        assert_eq!(s.lines, 3001);
        assert_eq!(s.top_lines[0], ("a".into(), 2000));
        assert_eq!(s.longest[0], (1, 2));
    }
}
