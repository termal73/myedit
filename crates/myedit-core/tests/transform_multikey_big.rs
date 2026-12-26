//! Multi-key external sort ("Ordenación avanzada": date, IPv4
//! descending, then a word) over data several times larger than its memory
//! budget: heap use must stay bounded and the output must be ordered.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use myedit_core::transform::extsort::{ExtSortConfig, ExternalSorter};
use std::cmp::Ordering as Cmp;

use myedit_core::transform::sort::{compare, Field, KeyDef, Rng, SortKey, SortSpec};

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
fn multi_key_sort_of_big_data_has_bounded_heap() {
    const LINES: usize = 300_000;
    const MEM: usize = 4 << 20;
    let spec = SortSpec::from_keys(&[
        KeyDef::new(
            SortKey::Date,
            Field::Column {
                delimiter: ";".into(),
                index: 1,
            },
        ),
        KeyDef {
            descending: true,
            ..KeyDef::new(
                SortKey::Ipv4,
                Field::Column {
                    delimiter: ";".into(),
                    index: 2,
                },
            )
        },
        KeyDef {
            ignore_case: true,
            ..KeyDef::new(SortKey::LocaleEs, Field::Word(3))
        },
    ]);
    let mut sorter = ExternalSorter::new(
        spec.clone(),
        ExtSortConfig {
            mem_limit: MEM,
            fan_in: 4,
            ..ExtSortConfig::default()
        },
    );
    let base = CURRENT.load(Ordering::Relaxed);
    PEAK.store(base, Ordering::Relaxed);

    let words = ["ñandú", "Nube", "árbol", "zorro", "oso", "abeja"];
    let mut rng = Rng(0xC0FFEE);
    let mut total_bytes = 0usize;
    for _ in 0..LINES {
        let r = rng.next_u64();
        let line = format!(
            "{:02}/{:02}/20{:02} 10:{:02};10.0.{}.{};x y {} relleno para alargar la línea un poco más",
            1 + r % 28,
            1 + (r >> 8) % 12,
            (r >> 16) % 30,
            (r >> 24) % 60,
            (r >> 32) % 4,
            (r >> 40) % 256,
            words[((r >> 48) % 6) as usize],
        );
        total_bytes += line.len() + 1;
        sorter.push(&line).unwrap();
    }
    assert!(
        total_bytes > 5 * MEM,
        "data must dwarf the budget: {total_bytes}"
    );
    assert!(sorter.run_files() > 4, "needs a multi-pass merge");

    let mut count = 0usize;
    let mut prev = String::new();
    sorter
        .finish(&mut |l| {
            if count > 0 {
                assert_ne!(compare(&spec, &prev, l), Cmp::Greater, "{prev} > {l}");
            }
            prev.clear();
            prev.push_str(l);
            count += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(count, LINES);

    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(base);
    assert!(
        peak < 3 * MEM,
        "peak heap {} KiB exceeds the bound for a {} KiB budget (data {} KiB)",
        peak >> 10,
        MEM >> 10,
        total_bytes >> 10
    );
}
