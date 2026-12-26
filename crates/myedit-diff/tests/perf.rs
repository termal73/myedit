//! Speed and memory of comparing two big files with few differences,
//! opened as documents (memory-mapped) exactly as the editor does.
//!
//! * `big_files_with_few_differences` (64 MB per side) runs with the
//!   normal test suite.
//! * `gigabyte_files_with_few_differences` (1 GB per side) is ignored by
//!   default; run it in release:
//!   `cargo test --release -p myedit-diff --test perf -- --ignored --nocapture`
//!
//! A counting allocator measures the peak heap allocated while diffing
//! (the files themselves are mapped, not allocated).

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use myedit_core::{Document, LoadState};
use myedit_diff::{diff_sources, Control, DiffOptions, Side};

struct Counting;
static CUR: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            let c = CUR.fetch_add(l.size(), Ordering::Relaxed) + l.size();
            PEAK.fetch_max(c, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        CUR.fetch_sub(l.size(), Ordering::Relaxed);
    }
}

#[global_allocator]
static A: Counting = Counting;

/// Writes `bytes` of numbered lines; `changes` lines are altered on the
/// right side and one block of 1000 lines is inserted in its middle.
fn write_pair(dir: &std::path::Path, bytes: u64, changes: u64) -> (PathBuf, PathBuf, u64, u64) {
    let pa = dir.join("left.txt");
    let pb = dir.join("right.txt");
    let mut fa = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(&pa).unwrap());
    let mut fb = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(&pb).unwrap());
    let line_len = 64u64;
    let lines = bytes / line_len;
    let every = lines / (changes + 1);
    let mut buf = String::new();
    let mut changed = 0;
    for i in 0..lines {
        buf.clear();
        use std::fmt::Write as _;
        let _ = writeln!(
            buf,
            "{i:012} lorem ipsum dolor sit amet, consectetur adip {:05}",
            i % 99991
        );
        fa.write_all(buf.as_bytes()).unwrap();
        if i == lines / 2 {
            for k in 0..1000 {
                writeln!(fb, "inserted block line {k}").unwrap();
            }
        }
        if i > 0 && i % every == 0 {
            writeln!(fb, "{i:012} CHANGED").unwrap();
            changed += 1;
        } else {
            fb.write_all(buf.as_bytes()).unwrap();
        }
    }
    fa.flush().unwrap();
    fb.flush().unwrap();
    (pa, pb, lines, changed)
}

fn open_ready(p: &std::path::Path) -> Document {
    let mut d = Document::open(p).unwrap();
    let t = Instant::now();
    while !matches!(d.load_state(), LoadState::Ready) {
        d.poll();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(t.elapsed().as_secs() < 600, "indexing did not finish");
    }
    d
}

fn run(bytes: u64, changes: u64) -> (f64, usize) {
    let dir = std::env::temp_dir().join(format!("myedit-diff-perf-{}-{bytes}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (pa, pb, lines, changes) = write_pair(&dir, bytes, changes);
    let (secs, peak) = {
        let mut a = open_ready(&pa);
        let mut b = open_ready(&pb);
        let (sa, sb) = (a.snapshot(), b.snapshot());
        let base = CUR.load(Ordering::Relaxed);
        PEAK.store(base, Ordering::Relaxed);
        let t = Instant::now();
        let (d, st) = diff_sources(&sa, &sb, &DiffOptions::default(), &Control::default()).unwrap();
        let secs = t.elapsed().as_secs_f64();
        let peak = PEAK.load(Ordering::Relaxed) - base;
        assert_eq!(d.lines(Side::Left), lines + 1);
        assert_eq!(
            d.hunks().len() as u64,
            changes + 1,
            "{:?}",
            &d.hunks()[..5.min(d.hunks().len())]
        );
        assert_eq!(d.changed_lines(Side::Right), changes + 1000);
        assert_eq!(st.coarse, 0);
        eprintln!(
            "{} MB per side, {} lines: {:.2} s, peak heap {:.1} MB, {} windows",
            bytes >> 20,
            lines,
            secs,
            peak as f64 / 1048576.0,
            st.windows
        );
        (secs, peak)
    };
    let _ = std::fs::remove_dir_all(&dir);
    (secs, peak)
}

#[test]
fn big_files_with_few_differences() {
    let (_, peak) = run(64 << 20, 50);
    assert!(peak < 160 << 20, "peak heap {peak}");
}

#[test]
#[ignore]
fn gigabyte_files_with_few_differences() {
    let (secs, peak) = run(1 << 30, 200);
    assert!(peak < 160 << 20, "peak heap {peak}");
    assert!(secs < 20.0, "took {secs} s");
}
