//! Generates ~1 GB JSON Lines and ~1 GB single-array JSON files in %TEMP%
//! (reused if present) and measures layout, schema and filter throughput on
//! a memory-mapped `myedit_core::Document` snapshot.
//!
//! ```text
//! cargo run --release -p myedit-json --example bench_json [-- --size-mb 1024]
//! cargo run --release -p myedit-json --example bench_json -- --path FILE [--filter EXPR]
//! ```
//!
//! With `--path` only that file is measured (it is only read): detection,
//! layout, structure analysis and one filter, with process private bytes,
//! peak working set and minimum system available memory per phase.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use myedit_core::Document;
use myedit_json::{
    collect_matches, detect, AnalysisJob, Control, Filter, Layout, Source, SNIFF_BYTES,
};

const CITIES: [&str; 8] = [
    "Barcelona",
    "Madrid",
    "Zaragoza",
    "Valencia",
    "Sevilla",
    "Bilbao",
    "Terrassa",
    "Girona",
];
const NAMES: [&str; 10] = [
    "Ana", "Luis", "Eva", "Jordi", "Marta", "Pau", "Laura", "Sergio", "Núria", "Carlos",
];

fn record(i: u64, out: &mut Vec<u8>) {
    let r = i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 11;
    let name = NAMES[(r % 10) as usize];
    let city = CITIES[(r / 10 % 8) as usize];
    let age = 18 + r / 80 % 70;
    let tags = r / 5600 % 4;
    let _ = write!(
        out,
        r#"{{"id":{i},"user":{{"name":"{name} {}","email":"user{i}@example.com","age":{age},"address":{{"city":"{city}","zip":"08{:03}"}}}},"score":{}.{},"active":{},"tags":["#,
        r % 997,
        r % 1000,
        r % 100,
        r / 7 % 10,
        !r.is_multiple_of(3)
    );
    for t in 0..tags {
        if t > 0 {
            out.push(b',');
        }
        let _ = write!(out, r#""tag{}""#, (r >> t) % 12);
    }
    let _ = write!(
        out,
        r#"],"note":"pedido {i} \"urgente\" con texto libre {}","ts":"2026-11-{:02}T10:{:02}:00Z"}}"#,
        r % 99_991,
        1 + r % 28,
        r % 60
    );
}

fn generate(path: &Path, bytes: u64, array: bool) -> std::io::Result<()> {
    if path.metadata().is_ok_and(|m| m.len() >= bytes) {
        return Ok(());
    }
    eprintln!("Generando {} ({} MB)…", path.display(), bytes >> 20);
    let mut w = BufWriter::with_capacity(8 << 20, File::create(path)?);
    let mut buf = Vec::with_capacity(512);
    let mut written = 0u64;
    let mut i = 0u64;
    if array {
        w.write_all(b"[\n")?;
    }
    while written < bytes {
        buf.clear();
        if array && i > 0 {
            buf.extend_from_slice(b",\n");
        }
        record(i, &mut buf);
        if !array {
            buf.push(b'\n');
        }
        w.write_all(&buf)?;
        written += buf.len() as u64;
        i += 1;
    }
    if array {
        w.write_all(b"\n]\n")?;
    }
    w.flush()
}

fn gbps(bytes: u64, secs: f64) -> String {
    format!("{:.2} GB/s", bytes as f64 / secs / 1e9)
}

fn bench(path: &Path) {
    let mut doc = Document::open(path).expect("open");
    let snap = Arc::new(doc.snapshot());
    let len = Source::len(&*snap);
    println!("\n== {} ({:.2} GB)", path.display(), len as f64 / 1e9);
    let head = snap.read(0..SNIFF_BYTES.min(len));
    let t = Instant::now();
    let mode = detect(Some(path), &head, len).expect("JSON");
    println!(
        "detect: {mode:?} en {:.2} ms",
        t.elapsed().as_secs_f64() * 1e3
    );

    let t = Instant::now();
    let layout = Layout::build(&*snap, mode, &Control::default()).unwrap();
    let lt = t.elapsed().as_secs_f64();
    println!(
        "layout: {:?} en {:.3} s ({})",
        layout.kind,
        lt,
        gbps(len, lt)
    );

    let t = Instant::now();
    let job = AnalysisJob::spawn(snap.clone(), mode, None, || {});
    let mut first = None;
    while !job.is_finished() {
        if first.is_none() && job.schema().is_some() {
            first = Some(t.elapsed().as_secs_f64());
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let st = t.elapsed().as_secs_f64();
    let s = job.schema().unwrap();
    println!(
        "esquema (layout incluido): {:.3} s ({}), primer parcial a los {:.0} ms; {} registros, {} rutas, {} errores",
        st,
        gbps(len, st),
        first.unwrap_or(st) * 1e3,
        s.records,
        s.paths().len(),
        s.errors
    );

    for q in [
        r#".user.address.city == "Girona" and .user.age >= 80"#,
        r#".user.email == "user123456@example.com""#,
        r#".score > 99.5 and .active == true"#,
        r#".user.name ~ "^(Ana|Eva) 9\d\d$" and length(.tags) == 3"#,
        r#".tags[] == "tag7" and not (.user.address.city in ["Madrid", "Barcelona"])"#,
        r#".note icontains "URGENTE" and .user.age < 19"#,
    ] {
        let f = Filter::parse(q).unwrap();
        let t = Instant::now();
        let n = collect_matches(&*snap, &layout, &f).len();
        let ft = t.elapsed().as_secs_f64();
        println!(
            "filtro {q}\n    {n} coincidencias en {ft:.3} s ({})",
            gbps(len, ft)
        );
    }
}

#[derive(Clone, Copy, Default)]
struct Mem {
    private: u64,
    working: u64,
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
            avail: s.ullAvailPhys,
        }
    }
}

#[cfg(not(windows))]
fn mem() -> Mem {
    Mem::default()
}

/// Runs `f`, sampling memory every 20 ms, and prints time and memory.
fn measured<R>(name: &str, len: u64, f: impl FnOnce() -> R) -> R {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    let stop = AtomicBool::new(false);
    let (pp, pw, ma) = (
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(u64::MAX),
    );
    let start = mem();
    let t = Instant::now();
    let r = std::thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                let m = mem();
                pp.fetch_max(m.private, Ordering::Relaxed);
                pw.fetch_max(m.working, Ordering::Relaxed);
                ma.fetch_min(m.avail, Ordering::Relaxed);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        });
        let r = f();
        stop.store(true, Ordering::Relaxed);
        r
    });
    let d = t.elapsed().as_secs_f64();
    let mb = |b: u64| format!("{:.0} MB", b as f64 / (1 << 20) as f64);
    println!(
        "| {name:<28} | {d:>8.2} s | {:>10} | peak priv {:>8} | peak WS {:>8} | avail {:>8} -> min {:>8} |",
        gbps(len, d),
        mb(pp.load(Ordering::Relaxed)),
        mb(pw.load(Ordering::Relaxed)),
        mb(start.avail),
        mb(ma.load(Ordering::Relaxed)),
    );
    r
}

/// Measures one existing file (read-only).
fn bench_file(path: &Path, filter: &str) {
    let doc = measured("open", 0, || Document::open(path).expect("open"));
    let mut doc = doc;
    let snap = Arc::new(doc.snapshot());
    let len = Source::len(&*snap);
    println!(
        "== {} ({:.2} GB), direct reads: {}",
        path.display(),
        len as f64 / 1e9,
        doc.direct_reads()
    );
    let head = snap.read(0..SNIFF_BYTES.min(len));
    let mode = detect(Some(path), &head, len).expect("JSON");
    let layout = measured("layout", len, || {
        Layout::build(&*snap, mode, &Control::default()).unwrap()
    });
    let records = measured("analysis (layout + schema)", len, || {
        let job = AnalysisJob::spawn(snap.clone(), mode, None, || {});
        while !job.is_finished() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        job.schema().map_or(0, |s| s.records)
    });
    println!("   {records} records, layout {:?}", layout.kind);
    let f = Filter::parse(filter).unwrap();
    let n = measured("filter", len, || collect_matches(&*snap, &layout, &f).len());
    println!("   filter {filter}: {n} matches");
}

fn main() {
    let mut size_mb = 1024u64;
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--path") {
        let filter = args
            .iter()
            .position(|a| a == "--filter")
            .map_or(".a == 1", |j| args[j + 1].as_str());
        bench_file(Path::new(&args[i + 1]), filter);
        return;
    }
    if let Some(i) = args.iter().position(|a| a == "--size-mb") {
        size_mb = args[i + 1].parse().expect("--size-mb N");
    }
    let dir = std::env::temp_dir();
    let lines: PathBuf = dir.join("myedit-bench.ndjson");
    let array: PathBuf = dir.join("myedit-bench-array.json");
    generate(&lines, size_mb << 20, false).unwrap();
    generate(&array, size_mb << 20, true).unwrap();
    println!(
        "hilos: {}",
        std::thread::available_parallelism().map_or(1, |n| n.get())
    );
    bench(&lines);
    bench(&array);
}
