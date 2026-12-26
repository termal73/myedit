//! Peak memory of a capped "find all": workers must not keep matches the cap
//! will discard. Its own test binary so the counting allocator only sees
//! this test.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use myedit_core::{Document, SearchQuery};

struct Peak;

static CUR: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Peak {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            let now = CUR.fetch_add(l.size(), Ordering::Relaxed) + l.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        p
    }

    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        CUR.fetch_sub(l.size(), Ordering::Relaxed);
    }
}

#[global_allocator]
static A: Peak = Peak;

/// The counters are global: tests must not overlap.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn capped_find_all_of_every_byte_uses_little_memory() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    const SIZE: usize = 200 << 20;
    let mut d = Document::from_text(&"a".repeat(SIZE));
    let m = SearchQuery::plain("a").compile().unwrap();
    let base = CUR.load(Ordering::Relaxed);
    PEAK.store(base, Ordering::Relaxed);
    let mut fa = d.find_all(&m, Some(1000));
    fa.join();
    let peak = PEAK.load(Ordering::Relaxed) - base;
    eprintln!(
        "find_all 200 MB of 'a', cap 1000: peak +{:.2} MB, results {} B",
        peak as f64 / 1e6,
        fa.memory_bytes()
    );
    assert_eq!(fa.found(), SIZE as u64);
    assert_eq!(fa.len(), 1000);
    assert!(fa.is_truncated());
    assert_eq!(fa.hit(999).unwrap().start, 999);
    // Before the fix every 16 MiB chunk held 16 M entries (~200 MB each).
    assert!(peak < 16 << 20, "peak {peak} bytes");
}

#[test]
fn dense_find_all_workers_share_one_budget() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // Every byte matches and the cap is large: all workers together must
    // not hold more than the cap (each one used to fill a whole cap before
    // the merger published it, ~2.7 GB for a dense regex on a big file).
    const SIZE: usize = 96 << 20;
    const CAP: u64 = 3_000_000;
    let mut d = Document::from_text(&"ab".repeat(SIZE / 2));
    let m = SearchQuery::regex("[ab]").compile().unwrap();
    let base = CUR.load(Ordering::Relaxed);
    PEAK.store(base, Ordering::Relaxed);
    let mut fa = d.find_all(&m, Some(CAP));
    fa.join();
    let peak = PEAK.load(Ordering::Relaxed) - base;
    eprintln!(
        "find_all 96 MB, every byte, cap {CAP}: peak +{:.2} MB, results {} B",
        peak as f64 / 1e6,
        fa.memory_bytes()
    );
    assert_eq!(fa.found(), SIZE as u64);
    assert_eq!(fa.len(), CAP);
    assert_eq!(fa.hit(CAP - 1).unwrap().start, CAP - 1);
    // Stored plus in-flight matches never exceed the cap. Workers keep 12
    // bytes per regex match (offset, line, length; equal lengths collapse
    // only when published) in Vecs that grow by doubling: up to 3x that
    // while one is reallocated. How many budget blocks sit in half-empty
    // Vecs at the peak depends on thread timing (+-24 bytes x 64 Ki per
    // block), so the bound is the worst case, not a typical run (~100-117
    // MB here). Without the shared budget each worker holds up to a whole
    // cap: 600+ MB on 12 threads.
    let results = fa.memory_bytes();
    let bound = results + 3 * 12 * CAP as usize + (16 << 20);
    assert!(
        peak < bound,
        "peak {peak} bytes, bound {bound}, results {results}"
    );
}
