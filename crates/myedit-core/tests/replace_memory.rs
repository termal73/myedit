//! Memory of a frequent "replace all" on a file read with unbuffered I/O:
//! building the new piece tree must not read the file through the mapping
//! (that paged the whole file into the working set: 10 GB for an 18 GiB
//! file with 1.1 M matches). Its own test binary so the process-wide
//! counters and the working set only see this test.

#![cfg(any(windows, target_os = "linux"))]

use std::collections::hash_map::DefaultHasher;
use std::hash::Hasher;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

mod common;

use myedit_core::{mapped_bytes_touched, Document, OpenOptions, ReadMode, SearchQuery};

/// ~260 MB.
const LINES: u64 = 6_500_000;
const WINDOW: usize = 8 << 20;

/// Line `i` of the test file (a match every 25 lines, ~1 KB apart; `\n`,
/// `\r\n` and lone `\r` terminators).
fn line(i: u64, mark: &str, out: &mut Vec<u8>) {
    if i.is_multiple_of(25) {
        out.extend_from_slice(mark.as_bytes());
    }
    out.extend_from_slice(format!("row {i:09} lorem ipsum dolor sit amet").as_bytes());
    out.extend_from_slice(match i % 11 {
        0 => b"\r\n",
        1 => b"\r",
        _ => b"\n",
    });
}

/// Streams the file content (with `mark` as the match text) to `sink` in
/// blocks; returns the number of lines.
fn generate(mark: &str, mut sink: impl FnMut(&[u8])) -> u64 {
    let mut buf = Vec::with_capacity(WINDOW + 4096);
    for i in 0..LINES {
        line(i, mark, &mut buf);
        if buf.len() >= WINDOW {
            sink(&buf);
            buf.clear();
        }
    }
    sink(&buf);
    LINES + 1
}

/// Resident memory of the process (Linux: `VmRSS`, which includes the
/// mapped file pages it touched).
#[cfg(target_os = "linux")]
fn working_set() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
        .map_or(0, |kb| kb * 1024)
}

#[cfg(windows)]
fn working_set() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: plain Win32 call writing into a properly sized struct.
    unsafe {
        let mut c: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb);
        c.WorkingSetSize as u64
    }
}

/// Runs `f` while sampling the working set every 5 ms; returns its result
/// and the peak growth over the working set before.
fn peak_growth<T>(f: impl FnOnce() -> T) -> (T, u64) {
    let base = working_set();
    let stop = Arc::new(AtomicBool::new(false));
    let peak = Arc::new(AtomicU64::new(base));
    let sampler = {
        let (stop, peak) = (Arc::clone(&stop), Arc::clone(&peak));
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                peak.fetch_max(working_set(), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(5));
            }
        })
    };
    let r = f();
    peak.fetch_max(working_set(), Ordering::Relaxed);
    stop.store(true, Ordering::Relaxed);
    sampler.join().unwrap();
    (r, peak.load(Ordering::Relaxed).saturating_sub(base))
}

fn open(p: &Path, read_mode: ReadMode) -> Document {
    let opts = OpenOptions {
        read_mode,
        ..OpenOptions::default()
    };
    let mut d = Document::open_with(p, &opts).unwrap();
    let deadline = Instant::now() + Duration::from_secs(300);
    while !d.line_count().complete {
        d.poll();
        assert!(Instant::now() < deadline, "indexing timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
    d
}

/// Hash of the whole document, read in bulk windows (unbuffered reads for
/// an uncached file).
fn content_hash(d: &Document) -> u64 {
    let mut h = DefaultHasher::new();
    let len = d.byte_len();
    let mut at = 0;
    while at < len {
        let e = (at + WINDOW as u64).min(len);
        h.write(&d.bytes(at..e));
        at = e;
    }
    h.finish()
}

#[test]
fn frequent_replace_of_an_uncached_file_does_not_page_it_in() {
    let dir = common::TempDir::new("replace-mem");
    let path = dir.join("big.txt");
    {
        use std::io::Write;
        let mut f = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
        generate("MARK ", |b| f.write_all(b).unwrap());
        f.flush().unwrap();
    }
    let mut want = DefaultHasher::new();
    let want_lines = generate("#", |b| want.write(b));
    let want = want.finish();
    let m = SearchQuery::plain("MARK ").compile().unwrap();

    // Replace all (plan in a worker, as the app does).
    let mut d = open(&path, ReadMode::Uncached);
    assert!(d.direct_reads());
    let before = mapped_bytes_touched();
    let snap = d.snapshot();
    let (plan, grew) = peak_growth(|| {
        std::thread::spawn(move || snap.plan_replace_all(&m, "#", None, None).unwrap())
            .join()
            .unwrap()
    });
    let touched = mapped_bytes_touched() - before;
    let n = d.apply_replace_plan(plan).unwrap();
    eprintln!(
        "replace all: {n} matches in {} MB, working set +{:.1} MB, {touched} mapped bytes",
        d.byte_len() >> 20,
        grew as f64 / 1e6
    );
    assert!(n > 200_000, "{n} matches");
    assert!(
        touched < 64 << 10,
        "{touched} bytes read through the mapping"
    );
    // The new tree (~2 pieces per match) and scan buffers; the whole file
    // (260 MB) used to be paged in.
    assert!(grew < 96 << 20, "working set grew by {grew} bytes");
    assert_eq!(d.line_count().known, want_lines);
    assert!(d.line_count().complete);
    assert_eq!(content_hash(&d), want, "replace all result");

    // The same edits from "find all" results (`replace_ranges`).
    let mut e = open(&path, ReadMode::Uncached);
    let ranges = {
        let m = SearchQuery::plain("MARK ").compile().unwrap();
        let mut fa = e.find_all(&m, None);
        fa.join();
        fa.ranges_in(0..e.byte_len(), usize::MAX)
    };
    assert_eq!(ranges.len() as u64, n);
    let before = mapped_bytes_touched();
    let (r, grew) = peak_growth(|| e.replace_ranges(&ranges, "#").unwrap());
    let touched = mapped_bytes_touched() - before;
    eprintln!(
        "replace_ranges: working set +{:.1} MB, {touched} mapped bytes",
        grew as f64 / 1e6
    );
    assert_eq!(r, n);
    assert!(
        touched < 64 << 10,
        "{touched} bytes read through the mapping"
    );
    assert!(grew < 96 << 20, "working set grew by {grew} bytes");
    assert_eq!(e.line_count().known, want_lines);
    assert_eq!(content_hash(&e), want, "replace_ranges result");

    // Same result as the cached (mapped) path, line by line on a sample.
    let mut c = open(&path, ReadMode::Cached);
    let m = SearchQuery::plain("MARK ").compile().unwrap();
    assert_eq!(c.replace_all(&m, "#").unwrap(), n);
    assert_eq!(c.line_count(), d.line_count());
    assert_eq!(content_hash(&c), want);
    for k in (0..want_lines)
        .step_by((want_lines / 1009) as usize)
        .chain([want_lines - 1])
    {
        assert_eq!(c.line(k), d.line(k), "line {k}");
        assert_eq!(c.line(k), e.line(k), "line {k}");
    }
    drop((c, d, e));
}
