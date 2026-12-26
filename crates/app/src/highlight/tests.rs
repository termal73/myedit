use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui::Visuals;
use myedit_core::Document;

use super::*;

fn kinds(lang: &str, text: &str) -> Vec<(String, Kind)> {
    lex_text(lang, text).into_iter().flatten().collect()
}

fn has(toks: &[(String, Kind)], text: &str, kind: Kind) -> bool {
    toks.iter().any(|(t, k)| t == text && *k == kind)
}

#[test]
fn rust_tokens() {
    let t = kinds(
        "rust",
        "#[derive(Debug)]\npub fn main() -> u32 { let s = r#\"a \"q\" b\"#; 'x'; &'a str; println!(\"{}\\n\", 0x1F); /* a /* nested */ c */ 1.5e3 } // fin",
    );
    assert!(has(&t, "#[derive(Debug)]", Kind::Preproc), "{t:?}");
    assert!(has(&t, "pub", Kind::Keyword));
    assert!(has(&t, "main", Kind::Function));
    assert!(has(&t, "u32", Kind::Type));
    assert!(has(&t, "r#\"a \"q\" b\"#", Kind::String), "{t:?}");
    assert!(has(&t, "'x'", Kind::String));
    assert!(has(&t, "'a", Kind::Type), "lifetime: {t:?}");
    assert!(has(&t, "println", Kind::Function));
    assert!(has(&t, "\\n", Kind::Escape));
    assert!(has(&t, "0x1F", Kind::Number));
    assert!(has(&t, "/* a /* nested */ c */", Kind::Comment), "{t:?}");
    assert!(has(&t, "1.5e3", Kind::Number));
    assert!(has(&t, "// fin", Kind::Comment));
}

#[test]
fn multiline_states_cross_lines() {
    let lines = lex_text("c", "int a; /* start\nstill comment\nend */ int b;");
    assert_eq!(lines[1], vec![("still comment".to_string(), Kind::Comment)]);
    assert!(lines[2].contains(&("end */".to_string(), Kind::Comment)));
    assert!(lines[2].contains(&("int".to_string(), Kind::Type)));
    let py = lex_text(
        "python",
        "x = '''doc\nmore\n''' + f\"v{x}\"\n@decor\ndef f(): pass",
    );
    assert_eq!(py[1], vec![("more".to_string(), Kind::String)]);
    assert!(
        py[2].contains(&("f\"v{x}\"".to_string(), Kind::String)),
        "{:?}",
        py[2]
    );
    assert!(py[3].contains(&("@decor".to_string(), Kind::Preproc)));
    assert!(py[4].contains(&("def".to_string(), Kind::Keyword)));
    let rs = lex_text("rust", "let s = \"one\ntwo\";");
    assert_eq!(rs[1][0], ("two\"".to_string(), Kind::String));
}

#[test]
fn data_formats() {
    let j = kinds("json", r#"{"name": "x", "n": -1.5, "ok": true, "z": null}"#);
    assert!(has(&j, "\"name\"", Kind::Key), "{j:?}");
    assert!(has(&j, "\"x\"", Kind::String));
    assert!(has(&j, "1.5", Kind::Number));
    assert!(has(&j, "true", Kind::Constant));
    let y = lex_text(
        "yaml",
        "# c\nkey: value\nlist:\n  - 12\n  - yes\ntext: |\n  block\n  more\nnext: 'q' # note",
    );
    assert!(y[0].contains(&("# c".into(), Kind::Comment)));
    assert!(y[1].contains(&("key".into(), Kind::Key)));
    assert!(y[1].contains(&("value".into(), Kind::String)));
    assert!(y[3].contains(&("12".into(), Kind::Number)));
    assert!(y[4].contains(&("yes".into(), Kind::Constant)));
    assert_eq!(y[6], vec![("block".into(), Kind::String)]);
    assert!(y[8].contains(&("next".into(), Kind::Key)));
    assert!(y[8].contains(&("# note".into(), Kind::Comment)));
    let toml = kinds("toml", "[package]\nname = \"x\" # c\nn = 3");
    assert!(has(&toml, "[package]", Kind::Section));
    assert!(has(&toml, "name", Kind::Key));
    let ini = kinds("ini", "; c\n[s]\nKey=Value\nflag = true");
    assert!(has(&ini, "; c", Kind::Comment));
    assert!(has(&ini, "Key", Kind::Key));
    assert!(has(&ini, "true", Kind::Constant));
    let csv = lex_text("csv", "a;b;c\n1;\"x;\ny\";3");
    assert_eq!(csv[0].len(), 3);
    assert_eq!(csv[0][1], ("b".to_string(), Kind::Column(1)));
    // The quoted field spans two lines; the column after it is the third.
    assert_eq!(csv[2].last().unwrap(), &("3".to_string(), Kind::Column(2)));
}

#[test]
fn markup_markdown_logs_scripts() {
    let x = lex_text(
        "xml",
        "<?xml version=\"1.0\"?>\n<a href=\"x\" b='y'>t &amp; <!-- c\nc --></a>",
    );
    assert!(x[0].iter().any(|(_, k)| *k == Kind::Preproc));
    assert!(x[1].contains(&("<a".into(), Kind::Tag)));
    assert!(x[1].contains(&("href".into(), Kind::Attr)));
    assert!(x[1].contains(&("\"x\"".into(), Kind::String)));
    assert!(x[1].contains(&("&amp;".into(), Kind::Constant)));
    assert!(
        x[2].contains(&("c -->".into(), Kind::Comment)),
        "{:?}",
        x[2]
    );
    assert!(x[2].contains(&("</a>".into(), Kind::Tag)));
    let md = lex_text("markdown", "# Título\nTexto **fuerte** y *énfasis* con `code` y [enlace](http://x).\n```rust\nlet a = 1;\n```\n- item\n> cita");
    assert_eq!(md[0], vec![("# Título".into(), Kind::Heading)]);
    assert!(md[1].contains(&("**fuerte**".into(), Kind::Strong)));
    assert!(md[1].contains(&("*énfasis*".into(), Kind::Emphasis)));
    assert!(md[1].contains(&("`code`".into(), Kind::Code)));
    assert!(md[1].contains(&("[enlace]".into(), Kind::Link)));
    assert_eq!(md[3], vec![("let a = 1;".into(), Kind::Code)]);
    assert!(md[5].contains(&("-".into(), Kind::Keyword)));
    assert!(md[6].contains(&(">".into(), Kind::Comment)));
    let log = kinds(
        "log",
        "2024-05-01T10:20:30.123Z ERROR [main] fallo \"x\" en http://a/b 42 WARN Info debug",
    );
    assert!(has(&log, "2024-05-01T10:20:30.123Z", Kind::Date), "{log:?}");
    assert!(has(&log, "ERROR", Kind::LogError));
    assert!(has(&log, "WARN", Kind::LogWarn));
    assert!(has(&log, "Info", Kind::LogInfo));
    assert!(has(&log, "debug", Kind::LogDebug));
    assert!(has(&log, "http://a/b", Kind::Link));
    assert!(has(&log, "42", Kind::Number));
    let bat = kinds(
        "batch",
        "@echo off\nREM comentario\n:etiqueta\nset X=%PATH%\nif exist \"a b\" goto fin",
    );
    assert!(has(&bat, "REM comentario", Kind::Comment));
    assert!(has(&bat, ":etiqueta", Kind::Function));
    assert!(has(&bat, "%PATH%", Kind::Variable));
    assert!(has(&bat, "goto", Kind::Keyword));
    let ps = kinds("powershell", "<# bloque #>\n$x = Get-ChildItem -Path . | Where-Object { $_.Length -gt 10 }\nif ($true) { \"a`n\" }");
    assert!(has(&ps, "<# bloque #>", Kind::Comment));
    assert!(has(&ps, "$x", Kind::Variable));
    assert!(has(&ps, "Get-ChildItem", Kind::Function));
    assert!(has(&ps, "-Path", Kind::Preproc));
    assert!(has(&ps, "-gt", Kind::Keyword));
    assert!(has(&ps, "$true", Kind::Constant));
    assert!(has(&ps, "`n", Kind::Escape));
    let sh = kinds(
        "shell",
        "echo \"$HOME\" # c\nx=a#b; for f in *; do echo ${f}; done",
    );
    assert!(has(&sh, "# c", Kind::Comment));
    assert!(!sh.iter().any(|(t, _)| t.starts_with("#b")), "{sh:?}");
    assert!(has(&sh, "${f}", Kind::Variable));
    let sql = kinds("sql", "SELECT id, COUNT(*) FROM t WHERE name = 'o''k' -- c");
    assert!(has(&sql, "SELECT", Kind::Keyword));
    assert!(has(&sql, "COUNT", Kind::Function));
    assert!(has(&sql, "-- c", Kind::Comment));
    let php = kinds("php", "<?php $a = 'x'; echo $a; ?>");
    assert!(has(&php, "<?php", Kind::Preproc));
    assert!(has(&php, "$a", Kind::Variable));
    assert!(has(&php, "echo", Kind::Keyword));
    let css = kinds(
        "css",
        "a:hover { color: #fff; margin: 0 10px; } @media x {}",
    );
    assert!(has(&css, "color", Kind::Key), "{css:?}");
    assert!(!has(&css, "a", Kind::Key));
    assert!(has(&css, "10px", Kind::Number));
    assert!(has(&css, "@media", Kind::Preproc));
}

#[test]
fn every_language_survives_arbitrary_bytes() {
    // Deterministic pseudo-random bytes, including invalid UTF-8.
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut bytes = Vec::new();
    for _ in 0..20_000 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let table = b"\"'`/*#<>-[]{}():;=%$@!\\ \tab01\xC3\xA9\xFF\n";
        bytes.push(table[(x % table.len() as u64) as usize]);
    }
    for (lang, def) in LANGUAGES.iter().enumerate() {
        let cx = LexCtx { lang, delim: b',' };
        let mut st = LexState::default();
        for line in bytes.split(|&b| b == b'\n') {
            let mut out = Vec::new();
            lex_line(cx, line, &mut st, &mut out);
            let mut prev = 0;
            for t in &out {
                assert!(
                    t.start < t.end && t.end as usize <= line.len(),
                    "{}",
                    def.id
                );
                assert!(t.start >= prev, "{} tokens overlap", def.id);
                prev = t.end;
            }
        }
    }
}

#[test]
fn detection_by_extension_name_and_content() {
    let none = BTreeMap::new();
    let id =
        |p: &str, first: &str| LANGUAGES[detect(Some(Path::new(p)), first.as_bytes(), &none)].id;
    assert_eq!(id("a/main.rs", ""), "rust");
    assert_eq!(id("X.PY", ""), "python");
    assert_eq!(id("w.csproj", ""), "xml");
    assert_eq!(id("datos.TSV", ""), "tsv");
    assert_eq!(id("app.log", ""), "log");
    // EmEditor macros are JavaScript.
    assert_eq!(id("Ordenar.jsee", ""), "javascript");
    assert_eq!(id(".bashrc", ""), "shell");
    assert_eq!(id("script", "#!/usr/bin/env python3"), "python");
    assert_eq!(id("noext", "<?xml version='1.0'?>"), "xml");
    assert_eq!(id("notes.txt", ""), "plain");
    let mut assoc = BTreeMap::new();
    assoc.insert("txt".to_string(), "markdown".to_string());
    assert_eq!(
        LANGUAGES[detect(Some(Path::new("a.txt")), b"", &assoc)].id,
        "markdown"
    );
    assert_eq!(LANGUAGES[detect(None, b"#!/bin/bash", &none)].id, "shell");
    for (i, l) in LANGUAGES.iter().enumerate() {
        assert_eq!(language_index(l.id), Some(i), "unique ids");
    }
}

#[test]
fn colours_are_readable_in_every_theme() {
    let kinds = [
        Kind::Keyword,
        Kind::Type,
        Kind::Constant,
        Kind::Number,
        Kind::String,
        Kind::Escape,
        Kind::Comment,
        Kind::Preproc,
        Kind::Function,
        Kind::Variable,
        Kind::Tag,
        Kind::Attr,
        Kind::Key,
        Kind::Section,
        Kind::Heading,
        Kind::Emphasis,
        Kind::Strong,
        Kind::Code,
        Kind::Link,
        Kind::LogError,
        Kind::LogWarn,
        Kind::LogInfo,
        Kind::LogDebug,
        Kind::Date,
    ]
    .into_iter()
    .chain((0..8).map(Kind::Column));
    for k in kinds {
        for v in [Visuals::light(), Visuals::dark()] {
            let bg = v.extreme_bg_color;
            let c = colors::color(k, v.dark_mode);
            // The current-line tint makes the background slightly lighter
            // or darker: keep a margin above WCAG's 3:1 for large text.
            let ratio = colors::contrast(c, bg);
            assert!(
                ratio >= 4.0,
                "{k:?} dark={} contrast {ratio:.2}",
                v.dark_mode
            );
        }
    }
}

/// A document whose lines are visible one after another (as the editor
/// asks for them).
fn visible(doc: &Document, first: u64, n: u64) -> Vec<(u64, u64)> {
    (first..first + n)
        .filter_map(|l| doc.offset_of_line(l).map(|o| (l, o)))
        .collect()
}

fn kinds_of(h: &Highlighter, doc: &Document, line: u64) -> Vec<(String, Kind)> {
    let off = doc.offset_of_line(line).unwrap();
    h.spans(line, off)
        .iter()
        .map(|s| (doc.text(s.start..s.end).into_owned(), s.kind))
        .collect()
}

#[test]
fn checkpoints_resume_and_edits_invalidate_only_what_follows() {
    let mut text = String::new();
    for i in 0..3000 {
        text.push_str(&format!("let v{i} = \"s\"; // c\n"));
    }
    let mut doc = Document::from_text(&text);
    let mut h = Highlighter::default();
    h.set_manual(language_index("rust"));
    h.prepare(&doc, &visible(&doc, 2000, 40));
    assert_eq!(h.last_work_lines, 2040, "first pass lexes from the top");
    assert!(h.checkpoint_count() >= 7);
    assert!(has(&kinds_of(&h, &doc, 2010), "let", Kind::Keyword));
    // Same view: nothing to do.
    h.prepare(&doc, &visible(&doc, 2000, 40));
    assert_eq!(h.last_work_lines, 0);
    // Scrolling resumes from the nearest checkpoint (line 1792), not from
    // the top.
    h.prepare(&doc, &visible(&doc, 2600, 40));
    assert_eq!(h.last_work_lines, 2640 - 1792);
    // Opening a block comment at line 100 turns the visible lines into a
    // comment: the checkpoints after it must be dropped.
    let at = doc.offset_of_line(100).unwrap();
    doc.insert(at, "/*").unwrap();
    h.prepare(&doc, &visible(&doc, 2600, 40));
    assert_eq!(kinds_of(&h, &doc, 2610).len(), 1);
    assert_eq!(kinds_of(&h, &doc, 2610)[0].1, Kind::Comment);
    // An edit below the view keeps the checkpoints above it.
    let before = h.checkpoint_count();
    let at = doc.offset_of_line(2900).unwrap();
    doc.insert(at, "x").unwrap();
    h.prepare(&doc, &visible(&doc, 2600, 40));
    assert!(h.checkpoint_count() >= before - 1);
    assert!(
        h.last_work_lines <= CHECKPOINT_LINES + 40,
        "{}",
        h.last_work_lines
    );
    // Undo restores code colours.
    doc.undo();
    doc.undo();
    h.prepare(&doc, &visible(&doc, 2600, 40));
    assert!(has(&kinds_of(&h, &doc, 2610), "let", Kind::Keyword));
}

#[test]
fn far_jumps_resync_with_bounded_work() {
    let line = "fn f(x: u32) -> u32 { x + 1 } // comentario\n";
    let doc = Document::from_text(&line.repeat(200_000));
    let mut h = Highlighter::default();
    h.set_manual(language_index("rust"));
    h.prepare(&doc, &visible(&doc, 150_000, 50));
    assert!(
        h.last_work_lines <= SYNC_LINES + 50,
        "{}",
        h.last_work_lines
    );
    assert!(has(&kinds_of(&h, &doc, 150_010), "fn", Kind::Keyword));
    // Scrolling a little further reuses the resync point.
    h.prepare(&doc, &visible(&doc, 150_100, 50));
    assert!(
        h.last_work_lines <= SYNC_LINES + 150,
        "{}",
        h.last_work_lines
    );
}

#[test]
fn long_lines_are_lexed_per_segment() {
    let mut text = "x".repeat(LONG_LINE as usize + 100_000);
    text.push_str(" \"cadena\" 123");
    text.push('\n');
    text.push_str("let a = 1;\n");
    let doc = Document::from_text(&text);
    let mut h = Highlighter::default();
    h.set_manual(language_index("rust"));
    let r = doc.line_range(0).unwrap();
    let last_seg = crate::text::seg_count_for_len(r.end - r.start) - 1;
    let seg_start = crate::text::seg_boundary(&doc, &r, last_seg);
    h.prepare(&doc, &[(0, seg_start), (1, doc.offset_of_line(1).unwrap())]);
    let spans = h.spans(0, seg_start);
    assert!(spans.iter().any(|s| s.kind == Kind::String), "{spans:?}");
    assert!(h.last_work_bytes < 64 << 10, "{}", h.last_work_bytes);
    assert!(has(&kinds_of(&h, &doc, 1), "let", Kind::Keyword));
}

/// Visible lines separated by fewer than MAX_CATCHUP_LINES lines that
/// hold far more than MAX_CATCHUP_BYTES (hidden by a fold or a filter):
/// the catch-up resyncs instead of lexing them all (finding M4), and so
/// does a resync point above long lines.
#[test]
fn catch_up_is_bounded_in_bytes() {
    let long = format!("let s = \"{}\";\n", "x".repeat(200_000));
    let mut text = String::from("fn a() {}\n");
    for _ in 0..400 {
        text.push_str(&long); // 80 MB of lines below LONG_LINE
    }
    text.push_str("fn b() {}\n");
    let doc = Document::from_text(&text);
    let mut h = Highlighter::default();
    h.set_manual(language_index("rust"));
    let first = doc.offset_of_line(0).unwrap();
    let end = doc.offset_of_line(401).unwrap();
    h.prepare(&doc, &[(0, first), (401, end)]);
    assert!(
        h.last_work_bytes <= MAX_CATCHUP_BYTES + 2 * 200_100,
        "{}",
        h.last_work_bytes
    );
    assert!(has(&kinds_of(&h, &doc, 401), "fn", Kind::Keyword));
    // A far jump into the long lines: the resync point is bounded too.
    let mut h = Highlighter::default();
    h.set_manual(language_index("rust"));
    h.prepare(&doc, &visible(&doc, 390, 1));
    assert!(
        h.last_work_bytes <= MAX_CATCHUP_BYTES + 2 * 200_100,
        "{}",
        h.last_work_bytes
    );
}

/// `kind_at` answers from the prepared lines by binary search and `None`
/// outside them (finding M5: it scanned every prepared line).
#[test]
fn kind_at_uses_the_prepared_lines_only() {
    let doc = Document::from_text(&"let s = \"(\"; // )\n".repeat(1000));
    let mut h = Highlighter::default();
    h.set_manual(language_index("rust"));
    h.prepare(&doc, &visible(&doc, 100, 50));
    let l = doc.offset_of_line(120).unwrap();
    assert_eq!(h.kind_at(l), Some(Kind::Keyword));
    assert_eq!(h.kind_at(l + 9), Some(Kind::String));
    assert_eq!(h.kind_at(l + 14), Some(Kind::Comment));
    assert!(!h.is_code(l + 9));
    assert_eq!(h.kind_at(doc.offset_of_line(10).unwrap()), None);
    assert_eq!(h.kind_at(doc.offset_of_line(400).unwrap()), None);
    assert_eq!(h.kind_at(doc.byte_len() + 10), None);
    // Every offset of the prepared lines agrees with a linear lookup.
    for line in 100..150 {
        let o = doc.offset_of_line(line).unwrap();
        for k in 0..doc.line_len(line).unwrap() {
            let want = h
                .spans(line, o)
                .iter()
                .find(|s| s.start <= o + k && o + k < s.end);
            assert_eq!(h.kind_at(o + k), want.map(|s| s.kind), "line {line} +{k}");
        }
    }
}

/// Deletes the synthetic file even if the test fails.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Highlighting a viewport deep inside a 1 GB file is fast and does a
/// bounded amount of work (memory: a handful of checkpoints and the
/// visible lines' tokens), however far into the file it is.
#[test]
fn one_gigabyte_file_viewport_is_fast_and_bounded() {
    const SIZE: u64 = 1 << 30;
    let path = std::env::temp_dir().join(format!("myedit-hl-1gb-{}.rs", std::process::id()));
    let _guard = TempFile(path.clone());
    {
        let block: String = (0..1000)
            .map(|i| {
                format!(
                    "    let value_{i} = compute(\"texto {i}\", 0x{i:04X}); /* bloque */ // fin\n"
                )
            })
            .collect();
        let mut f =
            std::io::BufWriter::with_capacity(8 << 20, std::fs::File::create(&path).unwrap());
        let mut written = 0u64;
        while written < SIZE {
            f.write_all(block.as_bytes()).unwrap();
            written += block.len() as u64;
        }
        f.flush().unwrap();
    }
    let mut doc = Document::open(&path).unwrap();
    let t0 = Instant::now();
    while !doc.line_count().complete {
        doc.poll();
        assert!(
            t0.elapsed() < Duration::from_secs(300),
            "indexing took too long"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let lines = doc.line_count().known;
    assert!(lines > 10_000_000, "{lines}");
    let mut h = Highlighter::default();
    let none = BTreeMap::new();
    h.detect_for(&doc, &none, 0);
    assert_eq!(LANGUAGES[h.language()].id, "rust");
    for frac in [0.5, 0.9, 0.25] {
        let first = (lines as f64 * frac) as u64;
        let segs = visible(&doc, first, 60);
        let t = Instant::now();
        h.prepare(&doc, &segs);
        let took = t.elapsed();
        assert!(
            took < Duration::from_millis(500),
            "viewport at {frac}: {took:?}"
        );
        assert!(
            h.last_work_lines <= SYNC_LINES + 60,
            "{}",
            h.last_work_lines
        );
        assert!(
            h.last_work_bytes <= MAX_CATCHUP_BYTES,
            "{}",
            h.last_work_bytes
        );
        assert!(has(&kinds_of(&h, &doc, first + 30), "let", Kind::Keyword));
        // Scrolling by a page reuses the resync point.
        let t = Instant::now();
        h.prepare(&doc, &visible(&doc, first + 60, 60));
        assert!(t.elapsed() < Duration::from_millis(500));
        assert!(h.last_work_lines <= SYNC_LINES + 120);
    }
    assert!(h.checkpoint_count() < 100, "{}", h.checkpoint_count());
    drop(doc);
}
