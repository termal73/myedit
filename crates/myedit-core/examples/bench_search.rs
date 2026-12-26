//! Search benchmark on a big file: find_next (match at the very end),
//! find_prev (match at the very start) and find_all, for literal,
//! case-insensitive literal, regex, regex without a literal prefix and whole
//! word queries. Prints GB/s.
//!
//! ```text
//! cargo run --release -p myedit-core --example bench_search [-- --path FILE] [--only find_all]
//! ```
//!
//! Defaults to `%TEMP%\myedit_bench_2g.txt` (generate it with the
//! `bench_open` example).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use myedit_core::{Document, Matcher, SearchQuery, DEFAULT_RESULT_CAP};

fn q(kind: &str, p: &str) -> Matcher {
    let q = match kind {
        "literal" => SearchQuery::plain(p),
        "ignore-case" => SearchQuery::plain(p).case_insensitive(),
        "whole-word" => SearchQuery::regex(format!(r"\b{p}\b")),
        _ => SearchQuery::regex(p),
    };
    q.compile().expect("valid query")
}

fn gbs(size: u64, d: Duration) -> f64 {
    size as f64 / d.as_secs_f64() / 1e9
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let arg = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let path = arg("--path")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("myedit_bench_2g.txt"));
    let only = arg("--only");
    let run = |s: &str| only.as_deref().is_none_or(|o| o == s);
    let mut doc = Document::open(&path)?;
    while !doc.line_count().complete {
        doc.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    let size = doc.byte_len();
    println!(
        "file: {} ({:.2} GiB, {} lines)",
        path.display(),
        size as f64 / (1u64 << 30) as f64,
        doc.line_count().known
    );
    // Warm the page cache.
    let _ = doc.find_next(&q("literal", "zzzzqqqq"), 0);

    if run("find_next") {
        println!("\nfind_next from 0 (match at the end of the file):");
        for (kind, p) in [
            ("literal", "NEEDLE-AT-THE-VERY-END"),
            ("ignore-case", "needle-at-the-very-end"),
            ("regex", r"\d{4}-\d{2}"),
            ("regex-noprefix", r"[A-Z]{6}"),
            ("whole-word", "VERY"),
        ] {
            let m = q(kind, p);
            let t = Instant::now();
            let r = doc.find_next(&m, 0);
            let d = t.elapsed();
            println!(
                "  {kind:<15} {p:<26} {d:>10.2?} {:>7.2} GB/s -> {r:?}",
                gbs(size, d)
            );
        }
    }
    if run("find_prev") {
        println!("\nfind_prev from the end (match at the start of the file):");
        for (kind, p) in [
            ("literal", "0000000000 dolor"),
            ("ignore-case", "0000000000 DOLOR"),
            ("regex", r"\d{4}-\d{2}"),
            ("regex-noprefix", r"[0-1]{10} [d-e]olor"),
            ("whole-word", "0000000000"),
        ] {
            let m = q(kind, p);
            let t = Instant::now();
            let r = doc.find_prev(&m, size);
            let d = t.elapsed();
            println!(
                "  {kind:<15} {p:<26} {d:>10.2?} {:>7.2} GB/s -> {r:?}",
                gbs(size, d)
            );
        }
    }
    if run("find_all") {
        println!("\nfind_all (count + store every match):");
        for (kind, p) in [
            ("literal", "NEEDLE-AT-THE-VERY-END"),
            ("literal", "lorem"),
            ("ignore-case", "LOREM"),
            ("ignore-case", "needle-at-the-very-end"),
            ("regex", r"\d{4}-\d{2}"),
            ("regex", r"\d{5}77777 "),
            ("regex-noprefix", r"\b[a-z]{11}\b"),
            ("whole-word", "sit"),
        ] {
            let m = q(kind, p);
            let t = Instant::now();
            let fa = doc.find_all(&m, Some(DEFAULT_RESULT_CAP));
            let mut first = None;
            while !fa.is_finished() {
                if first.is_none() && !fa.is_empty() {
                    first = Some(t.elapsed());
                }
                std::thread::sleep(Duration::from_micros(200));
            }
            let d = t.elapsed();
            let first = first.map_or_else(|| "-".to_string(), |f| format!("{f:.1?}"));
            println!(
                "  {kind:<15} {p:<26} {d:>10.2?} {:>7.2} GB/s  {:>9} matches  first result after {first}, {:.0} MB stored",
                gbs(size, d),
                fa.found(),
                fa.memory_bytes() as f64 / 1e6
            );
        }
    }
    Ok(())
}
