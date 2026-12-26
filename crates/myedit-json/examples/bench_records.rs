//! Generates a CSV file and SQL dumps (MySQL extended inserts and a
//! PostgreSQL `COPY` block) in %TEMP%, measures detection, layout,
//! analysis, filters and SQL-syntax plans on a memory-mapped
//! `myedit_core::Document` snapshot, with time, throughput and memory per
//! phase, then deletes the files (unless `--keep`).
//!
//! ```text
//! cargo run --release -p myedit-json --example bench_records [-- --size-mb 512] [--keep]
//! cargo run --release -p myedit-json --example bench_records -- --path FILE [--query "edad > 30"]
//! ```

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use myedit_core::Document;
use myedit_json::{
    detect_format, parse_query, parse_sql, run_plan, AnalysisJob, Control, Filter, Format, Layout,
    Plan, Source, SNIFF_BYTES,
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

fn row(i: u64) -> (u64, &'static str, u64, &'static str, u64, u64, u64, bool) {
    let r = i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 11;
    (
        i,
        NAMES[(r % 10) as usize],
        r % 997,
        CITIES[(r / 10 % 8) as usize],
        18 + r / 80 % 70,
        r % 100_000,
        1 + r % 28,
        !r.is_multiple_of(3),
    )
}

fn gen_csv(path: &Path, bytes: u64) -> std::io::Result<()> {
    let mut w = BufWriter::with_capacity(8 << 20, File::create(path)?);
    w.write_all(b"id,nombre,ciudad,edad,importe,fecha,activo,nota\n")?;
    let (mut written, mut i) = (0u64, 0u64);
    let mut buf = Vec::with_capacity(256);
    while written < bytes {
        buf.clear();
        let (id, name, n, city, age, amount, day, active) = row(i);
        let note = if i % 50 == 0 {
            format!("\"pedido {id}\nurgente, \"\"VIP\"\"\"")
        } else {
            format!("nota {}", n * 7)
        };
        let _ = writeln!(
            buf,
            "{id},{name} {n},{city},{age},{}.{:02},2026-11-{day:02},{active},{note}",
            amount / 100,
            amount % 100
        );
        w.write_all(&buf)?;
        written += buf.len() as u64;
        i += 1;
    }
    w.flush()
}

fn gen_mysql(path: &Path, bytes: u64) -> std::io::Result<()> {
    let mut w = BufWriter::with_capacity(8 << 20, File::create(path)?);
    w.write_all(b"-- MySQL dump 10.13\n/*!40101 SET NAMES utf8mb4 */;\nCREATE TABLE `clientes` (\n  `id` bigint NOT NULL,\n  `nombre` varchar(100),\n  `ciudad` varchar(50),\n  `edad` int,\n  `importe` decimal(12,2),\n  `fecha` date,\n  `activo` tinyint(1),\n  `nota` text,\n  PRIMARY KEY (`id`)\n) ENGINE=InnoDB;\n")?;
    let (mut written, mut i) = (0u64, 0u64);
    let mut buf = Vec::with_capacity(1 << 20);
    while written < bytes {
        buf.clear();
        buf.extend_from_slice(b"INSERT INTO `clientes` VALUES ");
        for k in 0..2000 {
            let (id, name, n, city, age, amount, day, active) = row(i);
            if k > 0 {
                buf.push(b',');
            }
            // Every 50th row carries a VIP note, as in the CSV, so the
            // `LIKE '%VIP%'` query matches in every format.
            let vip = if i % 50 == 0 { " VIP" } else { "" };
            let _ = write!(buf, "({id},'{name} {n}','{city}',{age},{}.{:02},'2026-11-{day:02}',{},'it\\'s; nota {}{vip}')", amount / 100, amount % 100, active as u8, n * 7);
            i += 1;
        }
        buf.extend_from_slice(b";\n");
        w.write_all(&buf)?;
        written += buf.len() as u64;
    }
    w.flush()
}

fn gen_pg(path: &Path, bytes: u64) -> std::io::Result<()> {
    let mut w = BufWriter::with_capacity(8 << 20, File::create(path)?);
    w.write_all(b"--\n-- PostgreSQL database dump\n--\nCREATE TABLE public.clientes (\n    id bigint NOT NULL,\n    nombre text,\n    ciudad text,\n    edad integer,\n    importe numeric(12,2),\n    fecha date,\n    activo boolean,\n    nota text\n);\nCOPY public.clientes (id, nombre, ciudad, edad, importe, fecha, activo, nota) FROM stdin;\n")?;
    let (mut written, mut i) = (0u64, 0u64);
    let mut buf = Vec::with_capacity(256);
    while written < bytes {
        buf.clear();
        let (id, name, n, city, age, amount, day, active) = row(i);
        // Every 50th row carries a VIP note, as in the CSV.
        let vip = if i % 50 == 0 { " VIP" } else { "" };
        let _ = writeln!(
            buf,
            "{id}\t{name} {n}\t{city}\t{age}\t{}.{:02}\t2026-11-{day:02}\t{}\tnota\\t{}{vip}",
            amount / 100,
            amount % 100,
            if active { 't' } else { 'f' },
            n * 7
        );
        w.write_all(&buf)?;
        written += buf.len() as u64;
        i += 1;
    }
    w.write_all(b"\\.\n")?;
    w.flush()
}

fn gbps(bytes: u64, secs: f64) -> String {
    format!("{:.2} GB/s", bytes as f64 / secs / 1e9)
}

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
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let kb = |k: &str| {
        s.lines()
            .find(|l| l.starts_with(k))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
            * 1024
    };
    Mem {
        private: kb("VmData:"),
        working: kb("VmRSS:"),
    }
}

/// Runs `f`, sampling memory every 20 ms; prints time and peak memory.
fn measured<R>(name: &str, len: u64, f: impl FnOnce() -> R) -> R {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    let stop = AtomicBool::new(false);
    let (pp, pw) = (AtomicU64::new(0), AtomicU64::new(0));
    let t = Instant::now();
    let r = std::thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                let m = mem();
                pp.fetch_max(m.private, Ordering::Relaxed);
                pw.fetch_max(m.working, Ordering::Relaxed);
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
        "| {name:<44} | {d:>7.2} s | {:>10} | pico privada {:>7} | pico WS {:>7} |",
        if len > 0 { gbps(len, d) } else { String::new() },
        mb(pp.load(Ordering::Relaxed)),
        mb(pw.load(Ordering::Relaxed)),
    );
    r
}

fn bench(path: &Path, queries: &[&str]) {
    let mut doc = measured("abrir", 0, || Document::open(path).expect("open"));
    let snap = Arc::new(doc.snapshot());
    let len = Source::len(&*snap);
    println!("\n== {} ({:.2} GB)", path.display(), len as f64 / 1e9);
    let head = snap.read(0..SNIFF_BYTES.min(len));
    let format = detect_format(Some(path), &head, len).expect("formato");
    println!("formato: {}", format.label());
    let layout = measured("layout", len, || {
        Layout::build_format(&*snap, format, &Control::default()).unwrap()
    });
    if let Some(c) = layout.csv() {
        println!(
            "   CSV: {} columnas, arranque de trozos {}",
            c.columns.len(),
            if c.sequential {
                "secuencial"
            } else {
                "paralelo (paridad de comillas)"
            }
        );
    }
    if let Some((s, t)) = layout.sql() {
        println!(
            "   SQL: tabla {} ({} filas)",
            s.tables[t].name, s.tables[t].rows
        );
    }
    let (records, layout) = measured("análisis (layout + esquema)", len, || {
        let job = AnalysisJob::spawn(snap.clone(), format, None, || {});
        while !job.is_finished() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        (job.schema().map_or(0, |s| s.records), job.layout().unwrap())
    });
    println!("   {records} registros");
    for q in queries {
        let n = if q.trim_start().starts_with('.') {
            let f = Filter::parse(q).unwrap();
            measured(&format!("filtro {}", short(q)), len, || {
                myedit_json::collect_matches(&*snap, &layout, &f).len()
            })
        } else {
            let plan: Plan = parse_sql(q).unwrap().plan().unwrap();
            measured(&format!("SQL {}", short(q)), len, || {
                let r = run_plan(&*snap, &layout, &plan);
                r.table.map_or(r.matches.len(), |t| t.rows.len())
            })
        };
        println!("   {q}\n      → {n}");
    }
    let _ = parse_query(".a == 1");
    if let Format::Csv(_) = format {
        // Forced sequential start states, for comparison.
        if let Format::Csv(d) = format {
            measured("layout CSV secuencial (comparación)", len, || {
                Layout::build_csv_with(&*snap, d, myedit_json::CHUNK, true, &Control::default())
                    .unwrap()
            });
        }
    }
}

fn short(q: &str) -> String {
    let s: String = q.chars().take(36).collect();
    if s.len() < q.len() {
        format!("{s}…")
    } else {
        s
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let opt = |k: &str| {
        args.iter()
            .position(|a| a == k)
            .map(|i| args[i + 1].clone())
    };
    println!(
        "hilos: {}",
        std::thread::available_parallelism().map_or(1, |n| n.get())
    );
    if let Some(p) = opt("--path") {
        let q = opt("--query").unwrap_or_else(|| "SELECT COUNT(*)".into());
        bench(Path::new(&p), &[q.as_str()]);
        return;
    }
    let size_mb: u64 = opt("--size-mb").map_or(512, |v| v.parse().expect("--size-mb N"));
    let keep = args.iter().any(|a| a == "--keep");
    let dir = std::env::temp_dir().join("myedit-bench-records");
    std::fs::create_dir_all(&dir).unwrap();
    let csv: PathBuf = dir.join("bench.csv");
    let my: PathBuf = dir.join("bench-mysql.sql");
    let pg: PathBuf = dir.join("bench-pg.sql");
    for (p, g) in [
        (&csv, gen_csv as fn(&Path, u64) -> std::io::Result<()>),
        (&my, gen_mysql),
        (&pg, gen_pg),
    ] {
        if !p.metadata().is_ok_and(|m| m.len() >= size_mb << 20) {
            let t = Instant::now();
            g(p, size_mb << 20).unwrap();
            println!(
                "generado {} en {:.1} s",
                p.display(),
                t.elapsed().as_secs_f64()
            );
        }
    }
    let queries = [
        ".ciudad == \"Girona\" and .edad >= 80",
        ".nombre == \"Ana 123\"",
        "edad > 30 AND ciudad = 'Madrid' AND importe BETWEEN 100 AND 200",
        "SELECT * WHERE nota LIKE '%VIP%' LIMIT 10",
        "SELECT id, importe WHERE ciudad = 'Bilbao' ORDER BY importe DESC LIMIT 5",
        "SELECT ciudad, COUNT(*), AVG(edad), MAX(importe) GROUP BY ciudad ORDER BY 2 DESC",
    ];
    bench(&csv, &queries);
    bench(&my, &queries);
    bench(&pg, &queries);
    if !keep {
        let _ = std::fs::remove_dir_all(&dir);
        println!("\nficheros borrados ({})", dir.display());
    }
}
