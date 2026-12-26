//! External merge sort for lines: bounded memory, temp files for the runs.
//!
//! Lines are pushed one by one; whenever the buffered lines reach
//! `mem_limit` bytes they are sorted and written to a temporary run file.
//! [`ExternalSorter::finish`] then k-way merges the runs (in several passes
//! when there are more than `fan_in` of them), stably: equal lines keep
//! their input order. When everything fits in memory no file is created.

use std::collections::BinaryHeap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use super::sort::{compare, Decorator, Rng, SortSpec, DECOR_LEN};

/// Length of the key prefixed to every line of a shuffle or of a
/// decorated sort (frequency, similarity, groups).
const KEY_LEN: usize = DECOR_LEN;

static COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug)]
pub struct ExtSortConfig {
    /// Approximate bytes of line data held in memory per run.
    pub mem_limit: usize,
    /// Directory for the run files.
    pub tmp_dir: PathBuf,
    /// Maximum runs merged at once.
    pub fan_in: usize,
}

impl Default for ExtSortConfig {
    fn default() -> Self {
        ExtSortConfig {
            mem_limit: 128 << 20,
            tmp_dir: std::env::temp_dir(),
            fan_in: 64,
        }
    }
}

/// A temp file removed when dropped.
struct Run(PathBuf);

impl Drop for Run {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub struct ExternalSorter {
    spec: SortSpec,
    cfg: ExtSortConfig,
    arena: String,
    entries: Vec<(usize, usize)>,
    runs: Vec<Run>,
    rng: Rng,
    lines: u64,
    decor: Option<Decorator>,
}

fn cmp_records(spec: &SortSpec, a: &str, b: &str) -> std::cmp::Ordering {
    if spec.shuffle.is_some() {
        a.as_bytes()[..KEY_LEN].cmp(&b.as_bytes()[..KEY_LEN])
    } else if spec.key.is_decorated() {
        a.as_bytes()[..KEY_LEN]
            .cmp(&b.as_bytes()[..KEY_LEN])
            .then_with(|| compare(spec, &a[KEY_LEN..], &b[KEY_LEN..]))
    } else {
        compare(spec, a, b)
    }
}

fn prefixed(spec: &SortSpec) -> bool {
    spec.shuffle.is_some() || spec.key.is_decorated()
}

impl ExternalSorter {
    pub fn new(spec: SortSpec, cfg: ExtSortConfig) -> ExternalSorter {
        let seed = spec.shuffle.unwrap_or(1);
        let decor = Decorator::for_spec(&spec);
        ExternalSorter {
            decor,
            spec,
            cfg,
            arena: String::new(),
            entries: Vec::new(),
            runs: Vec::new(),
            rng: Rng(seed | 1),
            lines: 0,
        }
    }

    /// Whether every line must go through [`observe`](Self::observe)
    /// before the first [`push`](Self::push) (sort by frequency).
    pub fn needs_prepass(&self) -> bool {
        self.decor.as_ref().is_some_and(Decorator::needs_prepass)
    }

    /// First pass of a sort that [`needs_prepass`](Self::needs_prepass).
    pub fn observe(&mut self, line: &str) {
        if let Some(d) = &mut self.decor {
            d.observe(line);
        }
    }

    /// Number of lines pushed so far.
    pub fn lines(&self) -> u64 {
        self.lines
    }

    /// Number of run files written so far.
    pub fn run_files(&self) -> usize {
        self.runs.len()
    }

    fn buffered(&self) -> usize {
        self.arena.len() + self.entries.len() * 3 * std::mem::size_of::<(usize, usize)>() / 2
    }

    fn new_run_path(&self) -> PathBuf {
        let n = COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        self.cfg
            .tmp_dir
            .join(format!("myedit-sort-{}-{t}-{n}.run", std::process::id()))
    }

    /// Adds one line (without its terminator, no `\n` inside).
    pub fn push(&mut self, line: &str) -> io::Result<()> {
        let start = self.arena.len();
        if self.spec.shuffle.is_some() {
            self.arena
                .push_str(&format!("{:016x}", self.rng.next_u64()));
        } else if let Some(d) = &mut self.decor {
            self.arena.push_str(&d.key(line));
        }
        self.arena.push_str(line);
        self.entries.push((start, self.arena.len()));
        self.lines += 1;
        if self.buffered() >= self.cfg.mem_limit {
            self.flush_run()?;
        }
        Ok(())
    }

    fn sort_buffer(&mut self) {
        let arena = &self.arena;
        let spec = &self.spec;
        self.entries
            .sort_by(|a, b| cmp_records(spec, &arena[a.0..a.1], &arena[b.0..b.1]));
    }

    fn flush_run(&mut self) -> io::Result<()> {
        if self.entries.is_empty() {
            return Ok(());
        }
        self.sort_buffer();
        let path = self.new_run_path();
        let run = Run(path.clone());
        let mut w = BufWriter::with_capacity(1 << 20, crate::source::create_private(&path)?);
        let mut last: Option<&str> = None;
        for &(a, b) in &self.entries {
            let l = &self.arena[a..b];
            if self.spec.unique && last == Some(l) {
                continue;
            }
            w.write_all(l.as_bytes())?;
            w.write_all(b"\n")?;
            last = Some(l);
        }
        w.flush()?;
        self.runs.push(run);
        self.entries.clear();
        self.arena.clear();
        self.arena.shrink_to(0);
        self.entries.shrink_to(0);
        Ok(())
    }

    /// Emits every line in order (each without a terminator).
    pub fn finish(mut self, emit: &mut dyn FnMut(&str) -> io::Result<()>) -> io::Result<()> {
        let strip = if prefixed(&self.spec) { KEY_LEN } else { 0 };
        if self.runs.is_empty() {
            self.sort_buffer();
            let mut last: Option<&str> = None;
            for &(a, b) in &self.entries {
                let l = &self.arena[a..b];
                if self.spec.unique && last == Some(l) {
                    continue;
                }
                emit(&l[strip..])?;
                last = Some(l);
            }
            return Ok(());
        }
        self.flush_run()?;
        let mut runs = std::mem::take(&mut self.runs);
        let fan = self.cfg.fan_in.max(2);
        while runs.len() > fan {
            let mut next = Vec::with_capacity(runs.len().div_ceil(fan));
            for group in runs.chunks(fan) {
                let path = self.new_run_path();
                let out = Run(path.clone());
                let mut w =
                    BufWriter::with_capacity(1 << 20, crate::source::create_private(&path)?);
                merge(&self.spec, group, &mut |l| {
                    w.write_all(l.as_bytes())?;
                    w.write_all(b"\n")
                })?;
                w.flush()?;
                next.push(out);
            }
            runs = next; // the merged inputs are deleted as they drop
        }
        merge(&self.spec, &runs, &mut |l| emit(&l[strip..]))
    }
}

struct Item<'a> {
    line: String,
    run: usize,
    spec: &'a SortSpec,
}

impl PartialEq for Item<'_> {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o) == std::cmp::Ordering::Equal
    }
}
impl Eq for Item<'_> {}
impl PartialOrd for Item<'_> {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Item<'_> {
    // BinaryHeap is a max-heap: reverse so the smallest line pops first;
    // ties go to the earlier run (stability).
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        cmp_records(self.spec, &self.line, &o.line)
            .then(self.run.cmp(&o.run))
            .reverse()
    }
}

fn read_line(r: &mut BufReader<File>, buf: &mut String) -> io::Result<bool> {
    buf.clear();
    if r.read_line(buf)? == 0 {
        return Ok(false);
    }
    if buf.ends_with('\n') {
        buf.pop();
    }
    Ok(true)
}

fn merge(
    spec: &SortSpec,
    runs: &[Run],
    emit: &mut dyn FnMut(&str) -> io::Result<()>,
) -> io::Result<()> {
    let mut readers: Vec<BufReader<File>> = Vec::with_capacity(runs.len());
    for r in runs {
        readers.push(BufReader::with_capacity(
            64 << 10,
            File::open(Path::new(&r.0))?,
        ));
    }
    let mut heap = BinaryHeap::with_capacity(runs.len());
    let mut buf = String::new();
    for (i, r) in readers.iter_mut().enumerate() {
        if read_line(r, &mut buf)? {
            heap.push(Item {
                line: std::mem::take(&mut buf),
                run: i,
                spec,
            });
        }
    }
    let mut last: Option<String> = None;
    while let Some(Item { line, run, .. }) = heap.pop() {
        if !(spec.unique && last.as_deref() == Some(line.as_str())) {
            emit(&line)?;
            if spec.unique {
                last = Some(line);
            }
        }
        if read_line(&mut readers[run], &mut buf)? {
            heap.push(Item {
                line: std::mem::take(&mut buf),
                run,
                spec,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transform::sort::{sort_lines, SortKey};
    use crate::transform::Ctx;

    fn run(spec: SortSpec, lines: &[String], mem: usize, fan: usize) -> (Vec<String>, usize) {
        let mut s = ExternalSorter::new(
            spec,
            ExtSortConfig {
                mem_limit: mem,
                fan_in: fan,
                ..ExtSortConfig::default()
            },
        );
        if s.needs_prepass() {
            for l in lines {
                s.observe(l);
            }
        }
        for l in lines {
            s.push(l).unwrap();
        }
        let files = s.run_files();
        let mut out = Vec::new();
        s.finish(&mut |l| {
            out.push(l.to_string());
            Ok(())
        })
        .unwrap();
        (out, files)
    }

    fn sample(n: usize, seed: u64) -> Vec<String> {
        let mut r = Rng(seed);
        (0..n)
            .map(|_| format!("k{}-{}", r.next_u64() % 50, r.next_u64() % 1000))
            .collect()
    }

    #[test]
    fn matches_in_memory_sort() {
        let lines = sample(5000, 3);
        let text = lines.join("\n");
        for spec in [
            SortSpec::new(SortKey::Alpha),
            SortSpec::new(SortKey::Natural).descending(),
            SortSpec::new(SortKey::Alpha).by_column("-", 1), // many ties: stability
            SortSpec::new(SortKey::Alpha).unique(),
            SortSpec::new(SortKey::Frequency).descending(),
            SortSpec::new(SortKey::Frequency).unique(),
            SortSpec::new(SortKey::Similarity).with_reference("k7-500"),
            SortSpec::new(SortKey::Group),
            SortSpec::new(SortKey::Natural)
                .by_field(crate::transform::sort::Field::Chars { start: 2, len: 2 }),
        ] {
            let want: Vec<String> = sort_lines(&text, &spec, &Ctx::default())
                .split('\n')
                .map(String::from)
                .collect();
            for (mem, fan) in [(1 << 30, 64), (4096, 64), (2048, 3)] {
                let (got, files) = run(spec.clone(), &lines, mem, fan);
                assert_eq!(got, want, "spec {spec:?} mem {mem} fan {fan}");
                if mem == 1 << 30 {
                    assert_eq!(files, 0);
                } else {
                    assert!(files > 3);
                }
            }
        }
    }

    #[test]
    fn shuffle_is_a_permutation() {
        let lines = sample(2000, 9);
        let (got, files) = run(SortSpec::shuffled(5), &lines, 2048, 4);
        assert!(files > 1);
        assert_ne!(got, lines);
        let (mut a, mut b) = (got, lines);
        a.sort();
        b.sort();
        assert_eq!(a, b);
    }

    #[test]
    fn empty_and_temp_cleanup() {
        let (got, _) = run(SortSpec::new(SortKey::Alpha), &[], 10, 4);
        assert!(got.is_empty());
        let dir = std::env::temp_dir().join(format!("myedit-extsort-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut s = ExternalSorter::new(
            SortSpec::new(SortKey::Alpha),
            ExtSortConfig {
                mem_limit: 100,
                tmp_dir: dir.clone(),
                fan_in: 2,
            },
        );
        for l in sample(500, 1) {
            s.push(&l).unwrap();
        }
        assert!(fs::read_dir(&dir).unwrap().count() > 2);
        s.finish(&mut |_| Ok(())).unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0, "run files removed");
        fs::remove_dir(&dir).unwrap();
    }
}
