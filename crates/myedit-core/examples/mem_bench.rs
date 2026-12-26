//! Memory benchmark: private bytes / peak commit / live heap for the main
//! operations on a huge file.
//!
//! ```text
//! cargo run --release -p myedit-core --example mem_bench -- FILE [NEEDLE] [REPLACEMENT]
//! ```
//!
//! Use a copy of the benchmark file (it is never written, but keep the
//! original pristine). Peaks are sampled every 2 ms by a monitor thread and
//! reset per phase.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use myedit_core::{DocEvent, Document, SearchQuery, MAX_HIGHLIGHT_MATCHES};

struct Counting;

static LIVE: AtomicU64 = AtomicU64::new(0);
static PEAK_LIVE: AtomicU64 = AtomicU64::new(0);
static ALLOCS: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            let now = LIVE.fetch_add(l.size() as u64, Ordering::Relaxed) + l.size() as u64;
            PEAK_LIVE.fetch_max(now, Ordering::Relaxed);
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        LIVE.fetch_sub(l.size() as u64, Ordering::Relaxed);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, l, new) };
        if !q.is_null() {
            if new >= l.size() {
                let now = LIVE.fetch_add((new - l.size()) as u64, Ordering::Relaxed)
                    + (new - l.size()) as u64;
                PEAK_LIVE.fetch_max(now, Ordering::Relaxed);
            } else {
                LIVE.fetch_sub((l.size() - new) as u64, Ordering::Relaxed);
            }
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        q
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

#[derive(Clone, Copy, Default)]
struct Mem {
    private: u64,
    working: u64,
}

#[cfg(windows)]
fn mem() -> Mem {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: plain Win32 call writing into a properly sized struct.
    unsafe {
        let mut c: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut c as *mut _ as *mut PROCESS_MEMORY_COUNTERS,
            c.cb,
        );
        Mem {
            private: c.PrivateUsage as u64,
            working: c.WorkingSetSize as u64,
        }
    }
}

#[cfg(not(windows))]
fn mem() -> Mem {
    Mem::default()
}

struct Monitor {
    peak_private: AtomicU64,
    peak_ws: AtomicU64,
    stop: AtomicBool,
}

fn mb(b: u64) -> String {
    format!("{:.0} MB", b as f64 / (1 << 20) as f64)
}

struct Phase<'a> {
    mon: &'a Monitor,
    name: &'static str,
    t: Instant,
    allocs: u64,
}

fn phase<'a>(mon: &'a Monitor, name: &'static str) -> Phase<'a> {
    let m = mem();
    mon.peak_private.store(m.private, Ordering::Relaxed);
    mon.peak_ws.store(m.working, Ordering::Relaxed);
    PEAK_LIVE.store(LIVE.load(Ordering::Relaxed), Ordering::Relaxed);
    Phase {
        mon,
        name,
        t: Instant::now(),
        allocs: ALLOCS.load(Ordering::Relaxed),
    }
}

impl Phase<'_> {
    fn end(self, extra: &str) -> Duration {
        let d = self.t.elapsed();
        self.end_at(d, extra)
    }

    fn end_at(self, d: Duration, extra: &str) -> Duration {
        let m = mem();
        let pp = self.mon.peak_private.load(Ordering::Relaxed).max(m.private);
        let pw = self.mon.peak_ws.load(Ordering::Relaxed).max(m.working);
        println!(
            "| {:<22} | {:>9.1?} | {:>9} | {:>9} | {:>9} | {:>9} | {:>11} | {} |",
            self.name,
            d,
            mb(m.private),
            mb(pp),
            mb(pw),
            mb(LIVE.load(Ordering::Relaxed)),
            ALLOCS.load(Ordering::Relaxed) - self.allocs,
            extra
        );
        d
    }
}

fn poll_events(doc: &mut Document, ev: &mut Vec<DocEvent>) {
    ev.extend(doc.poll());
}

fn main() {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .expect("usage: mem_bench FILE [NEEDLE] [REPLACEMENT]");
    let needle = args.next().unwrap_or_else(|| "lorem".into());
    let repl = args.next().unwrap_or_else(|| "LOREM".into());

    let mon = Arc::new(Monitor {
        peak_private: AtomicU64::new(0),
        peak_ws: AtomicU64::new(0),
        stop: AtomicBool::new(false),
    });
    let m2 = Arc::clone(&mon);
    let sampler = std::thread::spawn(move || {
        while !m2.stop.load(Ordering::Relaxed) {
            let m = mem();
            m2.peak_private.fetch_max(m.private, Ordering::Relaxed);
            m2.peak_ws.fetch_max(m.working, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(2));
        }
    });

    println!("| phase                  |      time |   private | peak priv |   peak WS | live heap |      allocs | notes |");
    println!("|------------------------|-----------|-----------|-----------|-----------|-----------|-------------|-------|");
    phase(&mon, "baseline").end("");

    let p = phase(&mon, "open (first screen)");
    let mut doc = Document::open(&path).expect("open");
    p.end(&format!("{} bytes", doc.byte_len()));

    let p = phase(&mon, "full index");
    let mut ev = Vec::new();
    while !doc.line_count().complete {
        poll_events(&mut doc, &mut ev);
        std::thread::sleep(Duration::from_millis(5));
    }
    p.end(&format!("{} lines", doc.line_count().known));

    let m = SearchQuery::plain(needle.clone()).compile().expect("query");
    let p = phase(&mon, "find all");
    let fa = doc.find_all(&m, Some(MAX_HIGHLIGHT_MATCHES));
    let mut kept = 0usize;
    while !fa.is_finished() {
        kept += fa.poll_matches().len();
        std::thread::sleep(Duration::from_millis(5));
    }
    kept += fa.poll_matches().len();
    let found = fa.found();
    drop(fa);
    p.end(&format!("{found} matches ({kept} ranges kept)"));

    let p = phase(&mon, "replace all (plan)");
    let plan = doc
        .snapshot()
        .plan_replace_all(&m, &repl, None, None)
        .expect("plan");
    p.end(&format!("{} replacements", plan.count()));
    let p = phase(&mon, "replace all (apply)");
    let n = doc.apply_replace_plan(plan).expect("apply");
    poll_events(&mut doc, &mut ev);
    let t = p.t.elapsed();
    p.end_at(
        t,
        &format!(
            "{n} replaced, {} pieces, undo mem {}",
            doc.piece_count(),
            mb(doc.undo_memory())
        ),
    );
    let p = phase(&mon, "line(1000) after repl.");
    let l = doc.line(1000).map(|s| s.len()).unwrap_or(0);
    p.end(&format!("len {l}"));

    let p = phase(&mon, "undo");
    let r = doc.undo();
    poll_events(&mut doc, &mut ev);
    p.end(&format!("ok={} can_redo={}", r.is_some(), doc.can_redo()));
    let p = phase(&mon, "redo");
    let r = doc.redo();
    poll_events(&mut doc, &mut ev);
    let t = p.t.elapsed();
    p.end_at(
        t,
        &format!("ok={} pieces={}", r.is_some(), doc.piece_count()),
    );
    let p = phase(&mon, "undo again");
    let r = doc.undo();
    poll_events(&mut doc, &mut ev);
    p.end(&format!("ok={}", r.is_some()));

    let p = phase(&mon, "200k small edits");
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let len = doc.byte_len();
    for i in 0..200_000u64 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let mut at = x % len;
        while !doc.is_char_boundary(at) {
            at -= 1;
        }
        if i % 10 == 9 {
            let _ = doc.delete(at..(at + 1).min(doc.byte_len()));
        } else {
            let _ = doc.insert(at, "x");
        }
    }
    poll_events(&mut doc, &mut ev);
    let t = p.t.elapsed();
    p.end_at(
        t,
        &format!(
            "{} pieces, undo mem {}",
            doc.piece_count(),
            mb(doc.undo_memory())
        ),
    );

    let p = phase(&mon, "typing 50k chars");
    let mut at = doc.byte_len() / 2;
    while !doc.is_char_boundary(at) {
        at -= 1;
    }
    for _ in 0..50_000 {
        let _ = doc.insert(at, "a");
        at += 1;
    }
    poll_events(&mut doc, &mut ev);
    p.end(&format!("{} pieces", doc.piece_count()));

    let p = phase(&mon, "drop document");
    drop(doc);
    p.end("");

    let trims: Vec<_> = ev
        .iter()
        .filter(|e| matches!(e, DocEvent::UndoTrimmed { .. }))
        .collect();
    println!("events: undo trims = {trims:?}");
    mon.stop.store(true, Ordering::Relaxed);
    let _ = sampler.join();
}
