//! External merge sort over data several times larger than its memory
//! budget: heap use must stay bounded and the output must be sorted.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use myedit_core::transform::extsort::{ExtSortConfig, ExternalSorter};
use myedit_core::transform::sort::{Rng, SortKey, SortSpec};

struct Counting;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        if !p.is_null() {
            let now = CURRENT.fetch_add(l.size(), Ordering::Relaxed) + l.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l);
        CURRENT.fetch_sub(l.size(), Ordering::Relaxed);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = System.realloc(p, l, new);
        if !q.is_null() {
            if new >= l.size() {
                let now = CURRENT.fetch_add(new - l.size(), Ordering::Relaxed) + new - l.size();
                PEAK.fetch_max(now, Ordering::Relaxed);
            } else {
                CURRENT.fetch_sub(l.size() - new, Ordering::Relaxed);
            }
        }
        q
    }
}

#[global_allocator]
static A: Counting = Counting;

#[test]
fn sorts_data_larger_than_memory_budget_with_bounded_heap() {
    const LINES: usize = 600_000;
    const MEM: usize = 4 << 20;
    let spec = SortSpec::new(SortKey::Alpha);
    let mut sorter = ExternalSorter::new(
        spec,
        ExtSortConfig {
            mem_limit: MEM,
            fan_in: 8,
            ..ExtSortConfig::default()
        },
    );
    let base = CURRENT.load(Ordering::Relaxed);
    PEAK.store(base, Ordering::Relaxed);

    let mut rng = Rng(0xDEADBEEF);
    let mut total_bytes = 0usize;
    for _ in 0..LINES {
        let line = format!(
            "{:016x}-some padding text to make the line longer",
            rng.next_u64()
        );
        total_bytes += line.len() + 1;
        sorter.push(&line).unwrap();
    }
    assert!(
        total_bytes > 6 * MEM,
        "data must dwarf the budget: {total_bytes}"
    );
    assert!(sorter.run_files() > 8, "needs a multi-pass merge");

    let mut count = 0usize;
    let mut prev = String::new();
    sorter
        .finish(&mut |l| {
            assert!(prev.as_str() <= l, "output out of order");
            prev.clear();
            prev.push_str(l);
            count += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(count, LINES);

    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(base);
    // Budget plus slack for sort scratch, write buffers and merge readers;
    // far below the ~27 MB of data.
    assert!(
        peak < 3 * MEM,
        "peak heap {} KiB exceeds the bound for a {} KiB budget (data {} KiB)",
        peak >> 10,
        MEM >> 10,
        total_bytes >> 10
    );
}
