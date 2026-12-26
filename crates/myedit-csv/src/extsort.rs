//! External merge sort of keyed records (bounded memory, temp-file runs).
//!
//! Entries carry typed keys, a sequence number (input order: ties keep it,
//! so the sort is stable) and an opaque payload (a raw CSV record, or
//! anything the caller encodes). Buffered entries are sorted and written
//! to a binary run file whenever they reach `mem_limit` bytes; the sorted
//! output is then a pull iterator k-way merging the runs (several passes
//! when there are more than `fan_in`). When everything fits in memory no
//! file is created.

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;

use myedit_core::transform::sort::natural_cmp;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// One sort key value.
#[derive(Clone, Debug, PartialEq)]
pub enum Key {
    /// Empty or not parseable as the key's type: sorts first.
    Missing,
    Num(f64),
    Text(String),
}

/// How one key position compares.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyOrder {
    /// Text keys compare in natural order (`a2` < `a10`).
    pub natural: bool,
    pub desc: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub keys: Vec<Key>,
    pub seq: u64,
    pub payload: Vec<u8>,
}

impl Entry {
    fn mem(&self) -> usize {
        64 + self.payload.len()
            + self
                .keys
                .iter()
                .map(|k| match k {
                    Key::Text(s) => 32 + s.len(),
                    _ => 32,
                })
                .sum::<usize>()
    }
}

fn cmp_key(a: &Key, b: &Key, o: KeyOrder) -> Ordering {
    let r = match (a, b) {
        (Key::Missing, Key::Missing) => Ordering::Equal,
        (Key::Missing, _) => Ordering::Less,
        (_, Key::Missing) => Ordering::Greater,
        (Key::Num(x), Key::Num(y)) => x.total_cmp(y),
        (Key::Num(_), Key::Text(_)) => Ordering::Less,
        (Key::Text(_), Key::Num(_)) => Ordering::Greater,
        (Key::Text(x), Key::Text(y)) => {
            if o.natural {
                natural_cmp(x, y, false)
            } else {
                x.cmp(y)
            }
        }
    };
    if o.desc {
        r.reverse()
    } else {
        r
    }
}

/// Compares the keys only.
pub fn cmp_keys(a: &[Key], b: &[Key], orders: &[KeyOrder]) -> Ordering {
    for (i, (x, y)) in a.iter().zip(b).enumerate() {
        let o = orders.get(i).copied().unwrap_or_default();
        match cmp_key(x, y, o) {
            Ordering::Equal => {}
            r => return r,
        }
    }
    a.len().cmp(&b.len())
}

fn cmp_entries(a: &Entry, b: &Entry, orders: &[KeyOrder]) -> Ordering {
    cmp_keys(&a.keys, &b.keys, orders).then(a.seq.cmp(&b.seq))
}

#[derive(Clone, Debug)]
pub struct SortConfig {
    /// Approximate bytes of entries held in memory per run.
    pub mem_limit: usize,
    pub tmp_dir: PathBuf,
    /// Maximum runs merged at once.
    pub fan_in: usize,
}

impl Default for SortConfig {
    fn default() -> Self {
        SortConfig {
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

pub struct ExtSorter {
    orders: Arc<Vec<KeyOrder>>,
    cfg: SortConfig,
    buf: Vec<Entry>,
    mem: usize,
    runs: Vec<Run>,
    pushed: u64,
}

fn write_entry(w: &mut impl Write, e: &Entry) -> io::Result<()> {
    w.write_all(&(e.keys.len() as u32).to_le_bytes())?;
    for k in &e.keys {
        match k {
            Key::Missing => w.write_all(&[0])?,
            Key::Num(x) => {
                w.write_all(&[1])?;
                w.write_all(&x.to_le_bytes())?;
            }
            Key::Text(s) => {
                w.write_all(&[2])?;
                w.write_all(&(s.len() as u32).to_le_bytes())?;
                w.write_all(s.as_bytes())?;
            }
        }
    }
    w.write_all(&e.seq.to_le_bytes())?;
    w.write_all(&(e.payload.len() as u64).to_le_bytes())?;
    w.write_all(&e.payload)
}

fn read_u32(r: &mut impl Read) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_u64(r: &mut impl Read) -> io::Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

/// `Ok(None)` at a clean end of file.
fn read_entry(r: &mut impl Read) -> io::Result<Option<Entry>> {
    let mut b = [0u8; 4];
    match r.read_exact(&mut b) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_le_bytes(b) as usize;
    let mut keys = Vec::with_capacity(n);
    for _ in 0..n {
        let mut t = [0u8; 1];
        r.read_exact(&mut t)?;
        keys.push(match t[0] {
            0 => Key::Missing,
            1 => Key::Num(f64::from_bits(read_u64(r)?)),
            _ => {
                let len = read_u32(r)? as usize;
                let mut s = vec![0u8; len];
                r.read_exact(&mut s)?;
                Key::Text(String::from_utf8(s).map_err(io::Error::other)?)
            }
        });
    }
    let seq = read_u64(r)?;
    let len = read_u64(r)? as usize;
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok(Some(Entry { keys, seq, payload }))
}

impl ExtSorter {
    pub fn new(orders: Vec<KeyOrder>, cfg: SortConfig) -> ExtSorter {
        ExtSorter {
            orders: Arc::new(orders),
            cfg,
            buf: Vec::new(),
            mem: 0,
            runs: Vec::new(),
            pushed: 0,
        }
    }

    /// Entries pushed so far.
    pub fn len(&self) -> u64 {
        self.pushed
    }

    pub fn is_empty(&self) -> bool {
        self.pushed == 0
    }

    /// Run files written so far.
    pub fn run_files(&self) -> usize {
        self.runs.len()
    }

    fn new_run_path(&self) -> PathBuf {
        let n = COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        self.cfg
            .tmp_dir
            .join(format!("myedit-csvsort-{}-{n}.run", std::process::id()))
    }

    pub fn push(&mut self, e: Entry) -> io::Result<()> {
        self.mem += e.mem();
        self.buf.push(e);
        self.pushed += 1;
        if self.mem >= self.cfg.mem_limit {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let orders = Arc::clone(&self.orders);
        self.buf.sort_by(|a, b| cmp_entries(a, b, &orders));
        let path = self.new_run_path();
        let run = Run(path.clone());
        let mut w = BufWriter::with_capacity(1 << 20, File::create(&path)?);
        for e in &self.buf {
            write_entry(&mut w, e)?;
        }
        w.flush()?;
        self.runs.push(run);
        self.buf = Vec::new();
        self.mem = 0;
        Ok(())
    }

    /// The entries in order.
    pub fn finish(mut self) -> io::Result<Sorted> {
        let orders = Arc::clone(&self.orders);
        if self.runs.is_empty() {
            self.buf.sort_by(|a, b| cmp_entries(a, b, &orders));
            return Ok(Sorted::Mem(std::mem::take(&mut self.buf).into_iter()));
        }
        self.flush()?;
        let mut runs = std::mem::take(&mut self.runs);
        let fan = self.cfg.fan_in.max(2);
        while runs.len() > fan {
            let mut next = Vec::with_capacity(runs.len().div_ceil(fan));
            let groups: Vec<Vec<Run>> = {
                let mut gs = Vec::new();
                let mut it = runs.into_iter().peekable();
                while it.peek().is_some() {
                    gs.push(it.by_ref().take(fan).collect());
                }
                gs
            };
            for group in groups {
                let path = self.new_run_path();
                let out = Run(path.clone());
                let mut w = BufWriter::with_capacity(1 << 20, File::create(&path)?);
                let mut m = Merge::new(group, Arc::clone(&orders))?;
                while let Some(e) = m.next_entry()? {
                    write_entry(&mut w, &e)?;
                }
                w.flush()?;
                next.push(out);
            }
            runs = next;
        }
        Ok(Sorted::Merge(Merge::new(runs, orders)?))
    }
}

struct Item {
    e: Entry,
    run: usize,
    orders: Arc<Vec<KeyOrder>>,
}

impl PartialEq for Item {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o) == Ordering::Equal
    }
}
impl Eq for Item {}
impl PartialOrd for Item {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Item {
    fn cmp(&self, o: &Self) -> Ordering {
        cmp_entries(&self.e, &o.e, &self.orders).reverse()
    }
}

pub struct Merge {
    readers: Vec<BufReader<File>>,
    heap: BinaryHeap<Item>,
    orders: Arc<Vec<KeyOrder>>,
    _runs: Vec<Run>,
}

impl Merge {
    fn new(runs: Vec<Run>, orders: Arc<Vec<KeyOrder>>) -> io::Result<Merge> {
        let mut readers = Vec::with_capacity(runs.len());
        for r in &runs {
            readers.push(BufReader::with_capacity(64 << 10, File::open(&r.0)?));
        }
        let mut heap = BinaryHeap::with_capacity(runs.len());
        for (i, r) in readers.iter_mut().enumerate() {
            if let Some(e) = read_entry(r)? {
                heap.push(Item {
                    e,
                    run: i,
                    orders: Arc::clone(&orders),
                });
            }
        }
        Ok(Merge {
            readers,
            heap,
            orders,
            _runs: runs,
        })
    }

    fn next_entry(&mut self) -> io::Result<Option<Entry>> {
        let Some(Item { e, run, .. }) = self.heap.pop() else {
            return Ok(None);
        };
        if let Some(n) = read_entry(&mut self.readers[run])? {
            self.heap.push(Item {
                e: n,
                run,
                orders: Arc::clone(&self.orders),
            });
        }
        Ok(Some(e))
    }
}

/// Sorted entries (pull).
pub enum Sorted {
    Mem(std::vec::IntoIter<Entry>),
    Merge(Merge),
}

impl Sorted {
    pub fn next_entry(&mut self) -> io::Result<Option<Entry>> {
        match self {
            Sorted::Mem(it) => Ok(it.next()),
            Sorted::Merge(m) => m.next_entry(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(n: u64) -> Vec<Entry> {
        let mut x = 12345u64;
        (0..n)
            .map(|i| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                Entry {
                    keys: vec![Key::Num((x % 50) as f64), Key::Text(format!("t{}", x % 7))],
                    seq: i,
                    payload: format!("row{i}").into_bytes(),
                }
            })
            .collect()
    }

    #[test]
    fn disk_merge_matches_memory_sort() {
        let orders = vec![
            KeyOrder {
                natural: false,
                desc: true,
            },
            KeyOrder::default(),
        ];
        let data = sample(5000);
        let mut want = data.clone();
        want.sort_by(|a, b| cmp_entries(a, b, &orders));
        for (mem, fan) in [(1 << 30, 64), (4096, 64), (2048, 3)] {
            let mut s = ExtSorter::new(
                orders.clone(),
                SortConfig {
                    mem_limit: mem,
                    fan_in: fan,
                    ..SortConfig::default()
                },
            );
            for e in data.clone() {
                s.push(e).unwrap();
            }
            if mem < 1 << 20 {
                assert!(s.run_files() > 3);
            }
            let mut out = s.finish().unwrap();
            let mut got = Vec::new();
            while let Some(e) = out.next_entry().unwrap() {
                got.push(e);
            }
            assert_eq!(got, want, "mem {mem} fan {fan}");
        }
    }
}
