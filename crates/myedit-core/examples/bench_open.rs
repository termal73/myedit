//! Benchmark: open a 2 GiB text file and measure time-to-first-screen, full
//! indexing time, random access, edits and search.
//!
//! ```text
//! cargo run --release -p myedit-core --example bench_open [-- --save] [--path FILE]
//! ```
//!
//! The file (`%TEMP%\myedit_bench_2g.txt`) is generated on first run.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use myedit_core::{Document, SaveOptions, SearchQuery, MAX_HIGHLIGHT_MATCHES};

const TARGET: u64 = 2 << 30;
const NEEDLE: &str = "NEEDLE-AT-THE-VERY-END";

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

fn generate(path: &PathBuf) -> std::io::Result<()> {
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
    let t = Instant::now();
    let mut w = BufWriter::with_capacity(8 << 20, File::create(path)?);
    let mut written = 0u64;
    let mut i = 0u64;
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let mut line = String::with_capacity(256);
    while written < TARGET {
        line.clear();
        use std::fmt::Write as _;
        let _ = write!(line, "{i:010} ");
        for _ in 0..rng.below(14) {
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

fn per_op(d: Duration, n: u32) -> String {
    format!("{:.2} µs/op", d.as_secs_f64() * 1e6 / f64::from(n))
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let do_save = args.iter().any(|a| a == "--save");
    let path = args
        .iter()
        .position(|a| a == "--path")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("myedit_bench_2g.txt"));
    if std::fs::metadata(&path)
        .map(|m| m.len() < TARGET)
        .unwrap_or(true)
    {
        generate(&path)?;
    }
    let size = std::fs::metadata(&path)?.len();
    println!(
        "file: {} ({:.2} GiB)",
        path.display(),
        size as f64 / (1u64 << 30) as f64
    );

    // --- open + first screen -------------------------------------------
    let t0 = Instant::now();
    let mut doc = Document::open(&path)?;
    let t_open = t0.elapsed();
    let mut shown = 0usize;
    for n in 0..60 {
        shown += doc.line(n).map_or(0, |l| l.len());
    }
    let lc0 = doc.line_count();
    let t_first = t0.elapsed();
    println!("open():                 {t_open:.2?}");
    println!(
        "first screen (60 lines): {t_first:.2?}  ({shown} bytes, {} lines known, ~{} estimated, complete={})",
        lc0.known, lc0.estimated, lc0.complete
    );

    // --- full index -----------------------------------------------------
    let mut samples = Vec::new();
    loop {
        doc.poll();
        let lc = doc.line_count();
        if samples.len() < 4
            && t0.elapsed() > Duration::from_millis(100 * (samples.len() as u64 + 1))
        {
            samples.push((
                t0.elapsed(),
                doc.indexing_progress(),
                lc.known,
                lc.estimated,
            ));
        }
        if lc.complete {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let t_index = t0.elapsed();
    let lines = doc.line_count().known;
    for (t, p, k, e) in samples {
        println!(
            "  progress @ {t:.0?}: {:.0}% ({k} lines, ~{e} estimated)",
            p * 100.0
        );
    }
    println!(
        "full index:             {t_index:.2?}  ({lines} lines, {:.2} GB/s)",
        size as f64 / t_index.as_secs_f64() / 1e9
    );

    // --- random access ---------------------------------------------------
    let mut rng = Rng(42);
    let n = 100_000;
    let t = Instant::now();
    let mut acc = 0usize;
    for _ in 0..n {
        acc += doc.line(rng.below(lines)).map_or(0, |l| l.len());
    }
    println!("random line(n):         {}", per_op(t.elapsed(), n));
    let t = Instant::now();
    for _ in 0..n {
        acc += doc.line_of_offset(rng.below(size)).unwrap_or(0) as usize;
    }
    println!("random line_of_offset:  {}", per_op(t.elapsed(), n));
    let t = Instant::now();
    let last = doc.line(lines - 2).map(|l| l.into_owned());
    println!("jump to last line:      {:.2?}  -> {last:?}", t.elapsed());

    // --- edits -------------------------------------------------------------
    let edits = 10_000;
    let t = Instant::now();
    for i in 0..edits {
        let line = rng.below(lines);
        let off = doc.offset_of_line(line).unwrap_or(0);
        doc.insert(off, if i % 2 == 0 { "edit " } else { "x\n" })
            .unwrap();
        doc.break_undo_coalescing();
    }
    println!(
        "random insert at line:  {}  ({} pieces)",
        per_op(t.elapsed(), edits),
        doc.piece_count()
    );
    let t = Instant::now();
    for _ in 0..1000 {
        acc += doc.line(rng.below(lines)).map_or(0, |l| l.len());
    }
    println!("line(n) after edits:    {}", per_op(t.elapsed(), 1000));
    let t = Instant::now();
    let mut undone = 0;
    while doc.undo().is_some() {
        undone += 1;
    }
    println!(
        "undo x{undone}:            {:.2?}  (dirty={})",
        t.elapsed(),
        doc.is_dirty()
    );

    // --- search ------------------------------------------------------------
    let m = SearchQuery::plain(NEEDLE)
        .compile()
        .map_err(std::io::Error::other)?;
    let t = Instant::now();
    let found = doc.find_next(&m, 0);
    let d = t.elapsed();
    println!(
        "find_next (whole file): {d:.2?}  ({:.2} GB/s) -> {found:?}",
        size as f64 / d.as_secs_f64() / 1e9
    );
    let mi = SearchQuery::plain(NEEDLE.to_lowercase())
        .case_insensitive()
        .compile()
        .map_err(std::io::Error::other)?;
    let t = Instant::now();
    let found = doc.find_next(&mi, 0);
    let d = t.elapsed();
    println!(
        "find_next (ignore case): {d:.2?}  ({:.2} GB/s) -> {found:?}",
        size as f64 / d.as_secs_f64() / 1e9
    );
    let t = Instant::now();
    let back = doc.find_prev(&m, doc.byte_len());
    println!("find_prev from end:     {:.2?} -> {back:?}", t.elapsed());
    let re = SearchQuery::regex(r"^\d{5}77777 ")
        .compile()
        .map_err(std::io::Error::other)?;
    let t = Instant::now();
    let all = doc.find_all(&re, None).wait();
    let d = t.elapsed();
    println!(
        "find_all regex:         {d:.2?}  ({} matches, {:.2} GB/s)",
        all.len(),
        size as f64 / d.as_secs_f64() / 1e9
    );
    let lit = SearchQuery::plain("adipiscing elit sit")
        .compile()
        .map_err(std::io::Error::other)?;
    let t = Instant::now();
    let fa = doc.find_all(&lit, Some(MAX_HIGHLIGHT_MATCHES));
    while !fa.is_finished() {
        std::thread::sleep(Duration::from_millis(1));
    }
    let (total, d) = (fa.found(), t.elapsed());
    let shown = fa.wait().len();
    println!(
        "find_all literal:       {d:.2?}  ({total} matches, {shown} reported for highlight, {:.2} GB/s)",
        size as f64 / d.as_secs_f64() / 1e9
    );

    // --- save --------------------------------------------------------------
    if do_save {
        doc.insert(0, "saved by bench\n").unwrap();
        let out = std::env::temp_dir().join("myedit_bench_2g.out.txt");
        let t = Instant::now();
        let rep = doc.save_as_blocking(&out, SaveOptions::default())?;
        let d = t.elapsed();
        println!(
            "save_as (blocking):     {d:.2?}  ({:.2} GB/s, {} bytes)",
            rep.bytes_written as f64 / d.as_secs_f64() / 1e9,
            rep.bytes_written
        );
        drop(doc);
        let _ = std::fs::remove_file(out);
    }
    std::hint::black_box(acc);
    Ok(())
}
