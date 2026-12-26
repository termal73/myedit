//! Benchmark for files larger than RAM: time, GB/s, process private bytes,
//! peak working set and system available memory for open, indexing,
//! scrolling to random spots and searching; plus the raw disk ceiling.
//!
//! ```text
//! cargo run --release -p myedit-core --example bench_huge -- --path FILE
//!     [--generate GIB] [--ceiling] [--mode auto|cached|uncached] [--skip PHASES]
//!     [--replace PAT --with REP] [--save-to OUT [--keep-saved]]
//! ```
//!
//! `--generate GIB` writes a synthetic text file (~460-byte lines, a needle
//! on the last line) at `--path` if it does not exist yet. `--ceiling`
//! measures sequential read throughput with unbuffered overlapped I/O,
//! buffered reads and a memory-mapped scan. The file is only ever read;
//! `--replace PAT --with REP` replaces every occurrence of the literal `PAT`
//! (planned in a worker, as the app does). `--save-to OUT` saves the
//! document as `OUT` (after an edit at the start if nothing was replaced);
//! `OUT` is deleted at the end unless `--keep-saved` is given.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use myedit_core::{Document, OpenOptions, ReadMode, SearchQuery, DEFAULT_RESULT_CAP};

const NEEDLE: &str = "NEEDLE-AT-THE-VERY-END";

#[derive(Clone, Copy, Default)]
struct Mem {
    private: u64,
    working: u64,
    peak_working: u64,
    avail: u64,
}

#[cfg(windows)]
fn mem() -> Mem {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: plain Win32 calls writing into properly sized structs.
    unsafe {
        let mut c: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut c as *mut _ as *mut PROCESS_MEMORY_COUNTERS,
            c.cb,
        );
        let mut s: MEMORYSTATUSEX = std::mem::zeroed();
        s.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        GlobalMemoryStatusEx(&mut s);
        Mem {
            private: c.PrivateUsage as u64,
            working: c.WorkingSetSize as u64,
            peak_working: c.PeakWorkingSetSize as u64,
            avail: s.ullAvailPhys,
        }
    }
}

#[cfg(not(windows))]
fn mem() -> Mem {
    Mem::default()
}

/// Samples memory every 20 ms; peaks/minimum are reset per phase.
struct Monitor {
    peak_private: AtomicU64,
    peak_ws: AtomicU64,
    min_avail: AtomicU64,
    stop: AtomicBool,
}

impl Monitor {
    fn reset(&self) -> Mem {
        let m = mem();
        self.peak_private.store(m.private, Ordering::Relaxed);
        self.peak_ws.store(m.working, Ordering::Relaxed);
        self.min_avail.store(m.avail, Ordering::Relaxed);
        m
    }

    fn sample(&self) {
        let m = mem();
        self.peak_private.fetch_max(m.private, Ordering::Relaxed);
        self.peak_ws.fetch_max(m.working, Ordering::Relaxed);
        self.min_avail.fetch_min(m.avail, Ordering::Relaxed);
    }
}

fn mb(b: u64) -> String {
    format!("{:.0} MB", b as f64 / (1 << 20) as f64)
}

fn gbs(bytes: u64, d: Duration) -> f64 {
    bytes as f64 / d.as_secs_f64() / 1e9
}

struct Phase<'a> {
    mon: &'a Monitor,
    name: String,
    t: Instant,
    start: Mem,
}

fn phase<'a>(mon: &'a Monitor, name: &str) -> Phase<'a> {
    let start = mon.reset();
    Phase {
        mon,
        name: name.to_string(),
        t: Instant::now(),
        start,
    }
}

impl Phase<'_> {
    fn end(self, extra: &str) -> Duration {
        let d = self.t.elapsed();
        self.mon.sample();
        let m = mem();
        println!(
            "| {:<34} | {:>9.2?} | {:>8} | {:>8} | {:>8} | {:>8} -> {:>8} (min {:>8}) | {} |",
            self.name,
            d,
            mb(m.private),
            mb(self.mon.peak_private.load(Ordering::Relaxed)),
            mb(self.mon.peak_ws.load(Ordering::Relaxed)),
            mb(self.start.avail),
            mb(m.avail),
            mb(self.mon.min_avail.load(Ordering::Relaxed)),
            extra
        );
        d
    }
}

fn header() {
    println!(
        "| {:<34} | {:>9} | {:>8} | {:>8} | {:>8} | {:^38} | notes |",
        "phase", "time", "private", "pk priv", "peak WS", "system available: start -> end (min)"
    );
    println!(
        "|{}|{}|{}|{}|{}|{}|-------|",
        "-".repeat(36),
        "-".repeat(11),
        "-".repeat(10),
        "-".repeat(10),
        "-".repeat(10),
        "-".repeat(40)
    );
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

fn generate(path: &Path, gib: u64) -> std::io::Result<()> {
    const WORDS: [&str; 8] = [
        "lorem",
        "ipsum",
        "dolor",
        "sit",
        "amet",
        "consectetur",
        "adipiscing",
        "elit",
    ];
    let target = gib << 30;
    let t = Instant::now();
    let mut w = BufWriter::with_capacity(8 << 20, File::create(path)?);
    let mut written = 0u64;
    let mut i = 0u64;
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let mut line = String::with_capacity(2048);
    while written + 64 < target {
        line.clear();
        use std::fmt::Write as _;
        let _ = write!(line, "{i:010} 2026-{:02}-{:02} ", 1 + i % 12, 1 + i % 28);
        for _ in 0..rng.below(140) {
            line.push_str(WORDS[rng.below(8) as usize]);
            line.push(' ');
        }
        line.push('\n');
        w.write_all(line.as_bytes())?;
        written += line.len() as u64;
        i += 1;
    }
    writeln!(w, "{NEEDLE}")?;
    w.flush()?;
    println!(
        "generated {} ({} lines) in {:.1?}",
        path.display(),
        i + 1,
        t.elapsed()
    );
    Ok(())
}

#[cfg(windows)]
mod ceiling {
    use super::*;
    use std::alloc::{alloc, dealloc, Layout};
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, ReadFile, WriteFile, CREATE_ALWAYS, FILE_FLAG_NO_BUFFERING,
        FILE_FLAG_OVERLAPPED, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Threading::CreateEventW;
    use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};

    struct Aligned(*mut u8, Layout);
    impl Aligned {
        fn new(n: usize) -> Aligned {
            let l = Layout::from_size_align(n, 4096).unwrap();
            // SAFETY: non-zero size.
            Aligned(unsafe { alloc(l) }, l)
        }
    }
    impl Drop for Aligned {
        fn drop(&mut self) {
            // SAFETY: allocated with this layout.
            unsafe { dealloc(self.0, self.1) }
        }
    }
    unsafe impl Send for Aligned {}

    fn open(path: &Path, flags: u32) -> HANDLE {
        let w: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: NUL-terminated path.
        unsafe {
            CreateFileW(
                w.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                flags,
                std::ptr::null_mut(),
            )
        }
    }

    /// Sequential unbuffered overlapped read with `qd` requests of `buf` bytes
    /// in flight; touches every 4 KiB of each buffer (like a consumer would).
    pub fn unbuffered(path: &Path, len: u64, buf: usize, qd: usize) -> (Duration, u64) {
        let h = open(path, FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED);
        let bufs: Vec<Aligned> = (0..qd).map(|_| Aligned::new(buf)).collect();
        let mut ovs: Vec<OVERLAPPED> = (0..qd)
            // SAFETY: zeroed OVERLAPPED is valid.
            .map(|_| unsafe { std::mem::zeroed() })
            .collect();
        for o in &mut ovs {
            // SAFETY: manual-reset event, unnamed.
            o.hEvent = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        }
        let t = Instant::now();
        let mut next = 0u64;
        let mut total = 0u64;
        let mut sum = 0u64;
        let mut issued = vec![false; qd];
        let issue = |k: usize, off: u64, ovs: &mut Vec<OVERLAPPED>| {
            let o = &mut ovs[k];
            o.Anonymous.Anonymous.Offset = off as u32;
            o.Anonymous.Anonymous.OffsetHigh = (off >> 32) as u32;
            // SAFETY: buffer and OVERLAPPED stay alive until the wait below.
            unsafe { ReadFile(h, bufs[k].0, buf as u32, std::ptr::null_mut(), o) };
        };
        for (k, iss) in issued.iter_mut().enumerate() {
            if next < len {
                issue(k, next, &mut ovs);
                *iss = true;
                next += buf as u64;
            }
        }
        let mut k = 0;
        while issued.iter().any(|&x| x) {
            if issued[k] {
                let mut got = 0u32;
                // SAFETY: waits for the request issued on this OVERLAPPED.
                unsafe { GetOverlappedResult(h, &ovs[k], &mut got, 1) };
                total += got as u64;
                // SAFETY: `got` bytes were written into the buffer.
                let s = unsafe { std::slice::from_raw_parts(bufs[k].0, got as usize) };
                sum += s.iter().step_by(4096).map(|&b| b as u64).sum::<u64>();
                if next < len {
                    issue(k, next, &mut ovs);
                    next += buf as u64;
                } else {
                    issued[k] = false;
                }
            }
            k = (k + 1) % qd;
        }
        let d = t.elapsed();
        for o in &ovs {
            // SAFETY: handles created above.
            unsafe { CloseHandle(o.hEvent) };
        }
        // SAFETY: handle opened above.
        unsafe { CloseHandle(h) };
        std::hint::black_box(sum);
        (d, total)
    }

    /// Sequential unbuffered overlapped write of `len` bytes to a new file
    /// with `qd` requests of `buf` bytes in flight (`qd` 1 is the shape of
    /// the save writer: one synchronous request at a time).
    pub fn unbuffered_write(path: &Path, len: u64, buf: usize, qd: usize) -> (Duration, u64) {
        let w: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: NUL-terminated path.
        let h = unsafe {
            CreateFileW(
                w.as_ptr(),
                GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_DELETE,
                std::ptr::null(),
                CREATE_ALWAYS,
                FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        let bufs: Vec<Aligned> = (0..qd).map(|_| Aligned::new(buf)).collect();
        for b in &bufs {
            // SAFETY: `buf` bytes allocated.
            unsafe { std::ptr::write_bytes(b.0, b'x', buf) };
        }
        let mut ovs: Vec<OVERLAPPED> = (0..qd)
            // SAFETY: zeroed OVERLAPPED is valid.
            .map(|_| unsafe { std::mem::zeroed() })
            .collect();
        for o in &mut ovs {
            // SAFETY: manual-reset event, unnamed.
            o.hEvent = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        }
        let t = Instant::now();
        let (mut next, mut total) = (0u64, 0u64);
        let mut issued = vec![false; qd];
        let issue = |k: usize, off: u64, ovs: &mut Vec<OVERLAPPED>| {
            let o = &mut ovs[k];
            o.Anonymous.Anonymous.Offset = off as u32;
            o.Anonymous.Anonymous.OffsetHigh = (off >> 32) as u32;
            // SAFETY: buffer and OVERLAPPED stay alive until the wait below.
            unsafe { WriteFile(h, bufs[k].0, buf as u32, std::ptr::null_mut(), o) };
        };
        for (k, iss) in issued.iter_mut().enumerate() {
            if next < len {
                issue(k, next, &mut ovs);
                *iss = true;
                next += buf as u64;
            }
        }
        let mut k = 0;
        while issued.iter().any(|&x| x) {
            if issued[k] {
                let mut got = 0u32;
                // SAFETY: waits for the request issued on this OVERLAPPED.
                unsafe { GetOverlappedResult(h, &ovs[k], &mut got, 1) };
                total += got as u64;
                if next < len {
                    issue(k, next, &mut ovs);
                    next += buf as u64;
                } else {
                    issued[k] = false;
                }
            }
            k = (k + 1) % qd;
        }
        let d = t.elapsed();
        for o in &ovs {
            // SAFETY: handles created above.
            unsafe { CloseHandle(o.hEvent) };
        }
        // SAFETY: handle opened above.
        unsafe { CloseHandle(h) };
        let _ = std::fs::remove_file(path);
        (d, total)
    }

    /// `threads` workers, each reading its next `buf`-sized block with a
    /// synchronous wait (the shape of parallel search workers).
    pub fn parallel_pread(path: &Path, len: u64, buf: usize, threads: usize) -> (Duration, u64) {
        let h = open(path, FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED) as usize;
        let next = AtomicU64::new(0);
        let total = AtomicU64::new(0);
        let t = Instant::now();
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    let b = Aligned::new(buf);
                    // SAFETY: manual-reset event.
                    let ev = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
                    loop {
                        let off = next.fetch_add(buf as u64, Ordering::Relaxed);
                        if off >= len {
                            break;
                        }
                        // SAFETY: zeroed OVERLAPPED is valid.
                        let mut o: OVERLAPPED = unsafe { std::mem::zeroed() };
                        o.hEvent = ev;
                        o.Anonymous.Anonymous.Offset = off as u32;
                        o.Anonymous.Anonymous.OffsetHigh = (off >> 32) as u32;
                        let mut got = 0u32;
                        // SAFETY: buffer/OVERLAPPED live until the wait returns.
                        unsafe {
                            ReadFile(h as HANDLE, b.0, buf as u32, std::ptr::null_mut(), &mut o);
                            GetOverlappedResult(h as HANDLE, &o, &mut got, 1);
                        }
                        // SAFETY: `got` bytes were written.
                        let sl = unsafe { std::slice::from_raw_parts(b.0, got as usize) };
                        std::hint::black_box(memchr::memchr_iter(b'\n', sl).count());
                        total.fetch_add(got as u64, Ordering::Relaxed);
                    }
                    // SAFETY: created above.
                    unsafe { CloseHandle(ev) };
                });
            }
        });
        let d = t.elapsed();
        // SAFETY: opened above.
        unsafe { CloseHandle(h as HANDLE) };
        (d, total.into_inner())
    }
}

fn buffered(path: &Path) -> std::io::Result<(Duration, u64)> {
    use std::io::Read;
    let mut f = File::open(path)?;
    let mut buf = vec![0u8; 8 << 20];
    let t = Instant::now();
    let mut total = 0u64;
    let mut lines = 0usize;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        lines += memchr::memchr_iter(b'\n', &buf[..n]).count();
        total += n as u64;
    }
    std::hint::black_box(lines);
    Ok((t.elapsed(), total))
}

fn mmap_scan(path: &Path, threads: usize) -> std::io::Result<(Duration, u64)> {
    let f = File::open(path)?;
    // SAFETY: read-only mapping of a file nobody writes during the benchmark.
    let m = unsafe { memmap2::Mmap::map(&f)? };
    let data: &[u8] = &m;
    let seg = 16usize << 20;
    let next = AtomicU64::new(0);
    let t = Instant::now();
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| loop {
                let off = next.fetch_add(seg as u64, Ordering::Relaxed) as usize;
                if off >= data.len() {
                    break;
                }
                let e = (off + seg).min(data.len());
                std::hint::black_box(memchr::memchr_iter(b'\n', &data[off..e]).count());
            });
        }
    });
    Ok((t.elapsed(), data.len() as u64))
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let arg = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let flag = |name: &str| args.iter().any(|a| a == name);
    let path = PathBuf::from(arg("--path").expect("--path FILE"));
    if let Some(g) = arg("--generate") {
        if !path.exists() {
            generate(&path, g.parse().expect("--generate GIB"))?;
        }
    }
    let skip = arg("--skip").unwrap_or_default();
    let run = |s: &str| !skip.split(',').any(|x| x == s);
    let size = std::fs::metadata(&path)?.len();

    let mon = Arc::new(Monitor {
        peak_private: AtomicU64::new(0),
        peak_ws: AtomicU64::new(0),
        min_avail: AtomicU64::new(u64::MAX),
        stop: AtomicBool::new(false),
    });
    let m2 = Arc::clone(&mon);
    let sampler = std::thread::spawn(move || {
        while !m2.stop.load(Ordering::Relaxed) {
            m2.sample();
            std::thread::sleep(Duration::from_millis(20));
        }
    });

    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    println!(
        "file: {} ({:.2} GiB), {} threads",
        path.display(),
        size as f64 / (1u64 << 30) as f64,
        threads
    );
    header();
    if flag("--ceiling") {
        #[cfg(windows)]
        for (buf, qd) in [
            (8usize << 20, 8usize),
            (8 << 20, 4),
            (4 << 20, 8),
            (1 << 20, 16),
        ] {
            let p = phase(
                &mon,
                &format!("ceiling unbuffered {}MB x QD{qd}", buf >> 20),
            );
            let (d, n) = ceiling::unbuffered(&path, size, buf, qd);
            p.end(&format!("{:.2} GB/s", gbs(n, d)));
        }
        #[cfg(windows)]
        for (buf, th) in [(8usize << 20, threads), (16 << 20, threads)] {
            let p = phase(
                &mon,
                &format!("ceiling {th} thr x sync {}MB unbuf", buf >> 20),
            );
            let (d, n) = ceiling::parallel_pread(&path, size, buf, th);
            p.end(&format!("{:.2} GB/s", gbs(n, d)));
        }
        let p = phase(&mon, "ceiling buffered read 8MB");
        let (d, n) = buffered(&path)?;
        p.end(&format!("{:.2} GB/s", gbs(n, d)));
        for th in [1, threads] {
            let p = phase(&mon, &format!("ceiling mmap scan {th} thr"));
            let (d, n) = mmap_scan(&path, th)?;
            p.end(&format!("{:.2} GB/s", gbs(n, d)));
        }
    }

    #[cfg(windows)]
    if let Some(gib) = arg("--ceiling-write") {
        // Write throughput next to the file (the written file is deleted).
        let len = gib.parse::<u64>().expect("--ceiling-write GIB") << 30;
        let out = path.with_extension("ceiling-write.tmp");
        for (buf, qd) in [(16usize << 20, 1usize), (16 << 20, 4)] {
            let p = phase(
                &mon,
                &format!("ceiling write unbuf {}MB x QD{qd}", buf >> 20),
            );
            let (d, n) = ceiling::unbuffered_write(&out, len, buf, qd);
            p.end(&format!("{:.2} GB/s", gbs(n, d)));
        }
        let p = phase(&mon, "ceiling write buffered 4MB + fsync");
        let t = Instant::now();
        {
            let mut w = BufWriter::with_capacity(4 << 20, File::create(&out)?);
            let block = vec![b'x'; 4 << 20];
            let mut n = 0u64;
            while n < len {
                w.write_all(&block)?;
                n += block.len() as u64;
            }
            w.into_inner().map_err(|e| e.into_error())?.sync_all()?;
        }
        let d = t.elapsed();
        let _ = std::fs::remove_file(&out);
        p.end(&format!("{:.2} GB/s", gbs(len, d)));
        return Ok(());
    }

    #[cfg(windows)]
    if flag("--ceiling-mapped") {
        let p = phase(&mon, "ceiling 12 thr x 8MB unbuf (mapped)");
        let f = File::open(&path)?;
        // SAFETY: read-only mapping kept alive (untouched) during the reads.
        let m = unsafe { memmap2::Mmap::map(&f)? };
        let (d, n) = ceiling::parallel_pread(&path, size, 8 << 20, threads);
        drop(m);
        p.end(&format!("{:.2} GB/s", gbs(n, d)));
        let p = phase(&mon, "ceiling 12 thr x 8MB unbuf (no map)");
        let (d, n) = ceiling::parallel_pread(&path, size, 8 << 20, threads);
        p.end(&format!("{:.2} GB/s", gbs(n, d)));
        return Ok(());
    }
    let p = phase(&mon, "open (first screen)");
    let mut doc = open_doc(&path, arg("--mode").as_deref())?;
    let first = doc.line(0).map(|l| l.len()).unwrap_or(0);
    p.end(&format!("line 0: {first} bytes"));

    let p = phase(&mon, "full index");
    while !doc.line_count().complete {
        doc.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    let d = p.end(&format!("{} lines", doc.line_count().known));
    println!("|   index throughput: {:.2} GB/s", gbs(size, d));
    let lines = doc.line_count().known;

    if run("jump") {
        let p = phase(&mon, "300 jumps to random lines");
        let mut rng = Rng(42);
        let mut worst = Duration::ZERO;
        let mut bytes = 0usize;
        for _ in 0..300 {
            let n = rng.below(lines);
            let t = Instant::now();
            // A screenful: 60 lines.
            for k in n..(n + 60).min(lines) {
                bytes += doc.line(k).map(|l| l.len()).unwrap_or(0);
            }
            worst = worst.max(t.elapsed());
        }
        p.end(&format!("worst screen {worst:.2?}, {bytes} bytes"));
    }

    let q = |p: &str, regex: bool| {
        let q = if regex {
            SearchQuery::regex(p)
        } else {
            SearchQuery::plain(p)
        };
        q.compile().expect("query")
    };
    let pat = |name: &str, default: &str| arg(name).unwrap_or_else(|| default.to_string());
    let (far, start_pat) = (pat("--far", NEEDLE), pat("--start", "0000000000 2026"));
    let (sparse, dense) = (
        pat("--sparse", r"\d{5}77777 "),
        pat("--dense", "consectetur"),
    );
    if run("find_next") {
        let p = phase(&mon, "find_next (far / absent)");
        let t = Instant::now();
        let r = doc.find_next(&q(&far, false), 0);
        let d = t.elapsed();
        p.end(&format!("{:.2} GB/s -> {r:?}", gbs(size, d)));
    }
    if run("find_prev") {
        let p = phase(&mon, "find_prev (start / absent)");
        let t = Instant::now();
        let r = doc.find_prev(&q(&start_pat, false), size);
        let d = t.elapsed();
        p.end(&format!("{:.2} GB/s -> {r:?}", gbs(size, d)));
    }
    if run("plan") {
        let p = phase(&mon, "replace-all plan (sequential scan)");
        let t = Instant::now();
        let plan = doc
            .snapshot()
            .plan_replace_all(&q(&far, false), "x", None, None)
            .expect("plan");
        let d = t.elapsed();
        p.end(&format!(
            "{:.2} GB/s, {} replacements",
            gbs(size, d),
            plan.count()
        ));
    }
    for (name, pat, regex) in [
        ("find_all literal (far / absent)", &far, false),
        ("find_all regex sparse", &sparse, true),
        ("find_all literal dense", &dense, false),
    ] {
        if !run("find_all") {
            continue;
        }
        let p = phase(&mon, name);
        let t = Instant::now();
        let fa = doc.find_all(&q(pat, regex), Some(DEFAULT_RESULT_CAP));
        let mut first = None;
        while !fa.is_finished() {
            if first.is_none() && !fa.is_empty() {
                first = Some(t.elapsed());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let d = t.elapsed();
        p.end(&format!(
            "{:.2} GB/s, {} matches, first after {}, results {}",
            gbs(size, d),
            fa.found(),
            first.map_or("-".into(), |f| format!("{f:.1?}")),
            mb(fa.memory_bytes() as u64)
        ));
    }
    let mut edited = false;
    if let Some(pat) = arg("--replace") {
        let with = arg("--with").unwrap_or_default();
        let p = phase(&mon, "replace all: plan (worker)");
        let t = Instant::now();
        let (snap, m) = (doc.snapshot(), q(&pat, false));
        let plan = std::thread::spawn(move || snap.plan_replace_all(&m, &with, None, None))
            .join()
            .expect("plan thread")
            .expect("plan");
        let d = t.elapsed();
        p.end(&format!(
            "{:.2} GB/s, {} replacements, {} mapped bytes",
            gbs(size, d),
            plan.count(),
            myedit_core::mapped_bytes_touched()
        ));
        let p = phase(&mon, "replace all: apply");
        let n = doc.apply_replace_plan(plan).expect("apply");
        p.end(&format!(
            "{n} replaced, {} pieces, {} lines",
            doc.piece_count(),
            doc.line_count().known
        ));
        edited = true;
    }
    let mut saved = None;
    if let Some(out) = arg("--save-to") {
        // An edit at the start (unless replaced), then "Guardar como" to `out`.
        let out = PathBuf::from(out);
        if !edited {
            doc.insert(0, "edited\n").expect("insert");
        }
        let p = phase(&mon, "save as (edited)");
        let t = Instant::now();
        let r = doc.save_as_blocking(&out, myedit_core::SaveOptions::default())?;
        let d = t.elapsed();
        p.end(&format!(
            "{:.2} GB/s, {} written",
            gbs(r.bytes_written, d),
            mb(r.bytes_written)
        ));
        let p = phase(&mon, "idle 5 s after save");
        std::thread::sleep(Duration::from_secs(5));
        p.end("");
        saved = (!flag("--keep-saved")).then_some(out);
    }
    let p = phase(&mon, "idle 2 s after everything");
    std::thread::sleep(Duration::from_secs(2));
    p.end("");
    let m = mem();
    println!(
        "process peak working set (lifetime): {}",
        mb(m.peak_working)
    );
    drop(doc);
    if let Some(out) = saved {
        let _ = std::fs::remove_file(out);
    }
    mon.stop.store(true, Ordering::Relaxed);
    let _ = sampler.join();
    Ok(())
}

fn open_doc(path: &Path, mode: Option<&str>) -> std::io::Result<Document> {
    let read_mode = match mode {
        Some("cached") => ReadMode::Cached,
        Some("uncached") => ReadMode::Uncached,
        _ => ReadMode::Auto,
    };
    let opts = OpenOptions {
        read_mode,
        ..OpenOptions::default()
    };
    let d = Document::open_with(path, &opts)?;
    println!("|   direct (unbuffered) bulk reads: {}", d.direct_reads());
    Ok(d)
}
