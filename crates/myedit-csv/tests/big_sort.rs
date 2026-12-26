//! Multi-key sort of a synthetic CSV much larger than the sort's memory
//! budget, through the whole document path (open, plan, apply as one undo
//! step): heap use stays bounded and the result is sorted.
//!
//! The default run uses a 48 MB file; the 1 GB run is `#[ignore]`d:
//!
//! ```text
//! cargo test --release -p myedit-csv --test big_sort -- --ignored --nocapture
//! ```

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::{BufWriter, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use myedit_core::{Document, LoadState};
use myedit_csv::extsort::SortConfig;
use myedit_csv::record::{for_each_record, Row};
use myedit_csv::sort::{sort_plan, KeyType, SortKeySpec, SortSpec};
use myedit_csv::values::parse_number;
use myedit_csv::CsvDialect;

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

const CITIES: [&str; 7] = [
    "Terrassa",
    "Zaragoza",
    "Barcelona",
    "Lugo",
    "Ávila",
    "Cádiz",
    "\"Sant Cugat, del Vallès\"",
];

fn run(target_mb: u64, mem_limit: usize) {
    let dir = std::env::temp_dir().join(format!(
        "myedit-csv-bigsort-{}-{target_mb}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("big.csv");
    let t0 = Instant::now();
    let mut rows = 0u64;
    {
        let mut w = BufWriter::with_capacity(1 << 20, std::fs::File::create(&path).unwrap());
        w.write_all(b"id,city,amount,note\r\n").unwrap();
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut written = 0u64;
        while written < target_mb << 20 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let city = CITIES[(x % 7) as usize];
            let line = format!(
                "{rows},{city},{}.{:02},\"nota {} con \"\"comillas\"\" y texto de relleno\"\r\n",
                (x >> 8) % 100_000,
                (x >> 40) % 100,
                x % 977
            );
            written += line.len() as u64;
            w.write_all(line.as_bytes()).unwrap();
            rows += 1;
        }
        w.flush().unwrap();
    }
    let gen = t0.elapsed();
    let mut doc = Document::open(&path).unwrap();
    while !matches!(doc.load_state(), LoadState::Ready) {
        doc.poll();
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let len = doc.byte_len();
    let d = CsvDialect::default();
    let spec = SortSpec {
        keys: vec![
            SortKeySpec {
                col: 1,
                ty: KeyType::Text,
                desc: false,
            },
            SortKeySpec {
                col: 2,
                ty: KeyType::Number,
                desc: true,
            },
        ],
        unique: false,
    };
    let base = CURRENT.load(Ordering::Relaxed);
    PEAK.store(base, Ordering::Relaxed);
    let t1 = Instant::now();
    let snap = doc.snapshot();
    let plan = sort_plan(
        &snap,
        &d,
        &spec,
        SortConfig {
            mem_limit,
            ..SortConfig::default()
        },
        None,
        None,
    )
    .unwrap();
    drop(snap);
    doc.apply_replace_plan(plan).unwrap();
    let sort_time = t1.elapsed();
    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(base);
    assert_eq!(doc.byte_len(), len, "same bytes");

    // Sorted: city ascending, amount descending within a city.
    let snap = doc.snapshot();
    let mut row = Row::default();
    let mut prev: Option<(String, f64)> = None;
    let mut n = 0u64;
    let mut bad = 0u64;
    for_each_record(&snap, 0..snap.len(), &d, None, None, |r| {
        row.load(&r, &d);
        if row.header {
            assert_eq!(r.bytes, b"id,city,amount,note");
            return true;
        }
        let city = row.value(1, &d).into_owned();
        let amount = parse_number(&row.value(2, &d), false).unwrap();
        if let Some((pc, pa)) = &prev {
            if *pc > city || (*pc == city && *pa < amount) {
                bad += 1;
            }
        }
        prev = Some((city, amount));
        n += 1;
        true
    })
    .unwrap();
    assert_eq!(bad, 0, "rows out of order");
    assert_eq!(n, rows);
    assert!(doc.can_undo());
    eprintln!(
        "big_sort: {} MB, {rows} rows; generate {gen:?}; sort+plan+apply {sort_time:?}; peak heap {} MB (sort budget {} MB)",
        len >> 20,
        peak >> 20,
        mem_limit >> 20
    );
    // Budget (with per-entry overhead) plus the plan's in-memory output
    // (at most 256 MB, the rest spilled to disk) plus slack.
    let bound = 3 * mem_limit + (len as usize).min(256 << 20) + (32 << 20);
    assert!(
        peak < bound,
        "peak heap {} MB above {} MB",
        peak >> 20,
        bound >> 20
    );
    drop(snap);
    drop(doc);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn multi_key_sort_48mb_bounded_heap() {
    run(48, 4 << 20);
}

#[test]
#[ignore = "1 GB: run with --release -- --ignored"]
fn multi_key_sort_1gb_bounded_heap() {
    run(1024, 128 << 20);
}
