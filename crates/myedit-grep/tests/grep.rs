use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use myedit_grep::*;
use tempfile::tempdir;

fn w(root: &Path, rel: &str, bytes: &[u8]) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, bytes).unwrap();
}

fn run(opts: GrepOptions) -> (Vec<FileResult>, GrepSummary) {
    let (mut f, s) = GrepSearch::start(opts).unwrap().collect();
    f.sort_by(|a, b| a.path.cmp(&b.path));
    (f, s)
}

fn names(f: &[FileResult], root: &Path) -> Vec<String> {
    f.iter()
        .map(|r| {
            r.path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect()
}

fn utf16le(s: &str, bom: bool) -> Vec<u8> {
    let mut v = if bom { vec![0xFF, 0xFE] } else { vec![] };
    for u in s.encode_utf16() {
        v.extend_from_slice(&u.to_le_bytes());
    }
    v
}

#[test]
fn finds_lines_columns_and_previews() {
    let d = tempdir().unwrap();
    w(d.path(), "a.txt", b"uno\ndos aguja aguja\r\ntres\nAGUJA\n");
    let (f, s) = run(GrepOptions::new(d.path(), SearchQuery::plain("aguja")));
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].count, 2);
    let h = &f[0].hits;
    assert_eq!((h[0].line, h[0].column, h[0].byte_col), (2, 5, 4));
    assert_eq!((h[1].line, h[1].column), (2, 11));
    assert_eq!(h[0].preview, "dos aguja aguja");
    assert_eq!(&h[0].preview[h[0].highlight.clone()], "aguja");
    assert_eq!(s.matches, 2);
    let (f, _) = run(GrepOptions::new(
        d.path(),
        SearchQuery::plain("aguja").case_insensitive(),
    ));
    assert_eq!(f[0].count, 3);
    assert_eq!(f[0].hits[2].line, 4);
}

#[test]
fn regex_and_whole_word() {
    let d = tempdir().unwrap();
    w(d.path(), "a.txt", b"cat concat cat_x cat\n");
    let (f, _) = run(GrepOptions::new(
        d.path(),
        SearchQuery::plain("cat").whole_word(),
    ));
    assert_eq!(f[0].count, 2);
    let (f, _) = run(GrepOptions::new(d.path(), SearchQuery::regex(r"c\w+t")));
    assert_eq!(f[0].count, 4);
}

#[test]
fn invalid_inputs_are_errors() {
    let d = tempdir().unwrap();
    assert!(GrepSearch::start(GrepOptions::new(d.path(), SearchQuery::regex("("))).is_err());
    assert!(GrepSearch::start(GrepOptions::new(d.path(), SearchQuery::plain(""))).is_err());
    assert!(GrepSearch::start(GrepOptions::new(
        d.path().join("nope"),
        SearchQuery::plain("x")
    ))
    .is_err());
}

#[test]
fn include_exclude_globs() {
    let d = tempdir().unwrap();
    for p in [
        "a.rs",
        "b.txt",
        "src/c.rs",
        "node_modules/x/d.rs",
        "docs/e.md",
        "docs/old/f.md",
    ] {
        w(d.path(), p, b"needle\n");
    }
    let mut o = GrepOptions::new(d.path(), SearchQuery::plain("needle"));
    o.include = "*.rs; *.md".into();
    o.exclude = "node_modules".into();
    let (f, _) = run(o.clone());
    assert_eq!(
        names(&f, d.path()),
        ["a.rs", "docs/e.md", "docs/old/f.md", "src/c.rs"]
    );
    o.exclude = "node_modules, docs/old".into();
    o.include = String::new();
    let (f, _) = run(o.clone());
    assert_eq!(
        names(&f, d.path()),
        ["a.rs", "b.txt", "docs/e.md", "src/c.rs"]
    );
    o.exclude = "*.rs".into();
    let (f, _) = run(o);
    assert_eq!(names(&f, d.path()), ["b.txt", "docs/e.md", "docs/old/f.md"]);
}

#[test]
fn gitignore_and_hidden_are_optional() {
    let d = tempdir().unwrap();
    w(d.path(), ".gitignore", b"ignored/\n");
    w(d.path(), "ignored/a.txt", b"needle");
    w(d.path(), ".hidden/b.txt", b"needle");
    w(d.path(), "ok.txt", b"needle");
    let mut o = GrepOptions::new(d.path(), SearchQuery::plain("needle"));
    let (f, _) = run(o.clone());
    assert_eq!(names(&f, d.path()), ["ignored/a.txt", "ok.txt"]);
    o.respect_gitignore = true;
    let (f, _) = run(o.clone());
    assert_eq!(names(&f, d.path()), ["ok.txt"]);
    o.include_hidden = true;
    let (f, _) = run(o);
    assert_eq!(names(&f, d.path()), [".hidden/b.txt", "ok.txt"]);
}

#[test]
fn binary_and_big_files_are_skipped() {
    let d = tempdir().unwrap();
    w(d.path(), "bin.dat", b"needle\0\0\x01\x02 needle");
    w(d.path(), "small.txt", b"needle");
    w(d.path(), "big.txt", &b"needle\n".repeat(1000));
    let mut o = GrepOptions::new(d.path(), SearchQuery::plain("needle"));
    o.max_file_size = 1000;
    let (f, s) = run(o);
    assert_eq!(names(&f, d.path()), ["small.txt"]);
    assert_eq!(s.skipped_binary, 1);
    assert_eq!(s.skipped_large, 1);
}

#[test]
fn encodings_are_detected() {
    let d = tempdir().unwrap();
    w(d.path(), "u8.txt", "café aguja\n".as_bytes());
    w(d.path(), "u8bom.txt", b"\xEF\xBB\xBFaguja\n");
    w(d.path(), "u16.txt", &utf16le("línea\naguja nueva\n", true));
    w(d.path(), "u16nobom.txt", &utf16le("hola\naguja\n", false));
    // Windows-1252: "pequeño aguja ñ" with 0xF1.
    w(d.path(), "w1252.txt", b"peque\xF1o aguja \xF1\n");
    let (f, _) = run(GrepOptions::new(d.path(), SearchQuery::plain("aguja")));
    assert_eq!(
        names(&f, d.path()),
        [
            "u16.txt",
            "u16nobom.txt",
            "u8.txt",
            "u8bom.txt",
            "w1252.txt"
        ]
    );
    assert_eq!(f[0].hits[0].line, 2);
    assert_eq!(f[0].encoding, "UTF-16 LE");
    assert_eq!(f[3].hits[0].column, 1, "BOM is not part of the text");
    assert_eq!(f[2].hits[0].column, 6);
    assert_eq!(f[4].encoding, "Windows-1252");
    assert_eq!(f[4].hits[0].preview, "pequeño aguja ñ");
    // A legacy-encoded accented query matches after transcoding.
    let (f, _) = run(GrepOptions::new(d.path(), SearchQuery::plain("pequeño")));
    assert_eq!(names(&f, d.path()), ["w1252.txt"]);
}

#[test]
fn hit_cap_keeps_exact_count_and_long_lines_are_clipped() {
    let d = tempdir().unwrap();
    w(d.path(), "m.txt", &b"x needle\n".repeat(100));
    let long = format!("{}needle{}\n", "a".repeat(500), "b".repeat(500));
    w(d.path(), "long.txt", long.as_bytes());
    let mut o = GrepOptions::new(d.path(), SearchQuery::plain("needle"));
    o.max_hits_per_file = 10;
    let (f, _) = run(o);
    assert_eq!(
        (f[1].count, f[1].hits.len(), f[1].truncated),
        (100, 10, true)
    );
    let p = &f[0].hits[0].preview;
    assert!(p.len() <= 210 && p.starts_with('\u{2026}') && p.ends_with('\u{2026}'));
    assert_eq!(&p[f[0].hits[0].highlight.clone()], "needle");
}

#[test]
fn large_file_uses_the_document_engine() {
    let d = tempdir().unwrap();
    let mut data = Vec::new();
    let line = b"lorem ipsum dolor sit amet\n";
    while data.len() < (SMALL_FILE as usize) + (1 << 20) {
        data.extend_from_slice(line);
    }
    let lines = data.len() / line.len();
    data.extend_from_slice("final ñandú needle\n".as_bytes());
    w(d.path(), "big.log", &data);
    let (f, _) = run(GrepOptions::new(d.path(), SearchQuery::plain("needle")));
    assert_eq!(f.len(), 1);
    let h = &f[0].hits[0];
    assert_eq!(h.line, lines as u64 + 1);
    assert_eq!(h.column, 13);
    assert_eq!(h.byte_col, 14);
    assert_eq!(h.preview, "final ñandú needle");
    let (f, _) = run(GrepOptions::new(d.path(), SearchQuery::plain("dolor")));
    assert_eq!(f[0].count, lines as u64);
}

#[test]
fn cancellation_stops_a_big_walk() {
    let d = tempdir().unwrap();
    for i in 0..3000 {
        w(d.path(), &format!("d{}/f{}.txt", i % 30, i), b"needle\n");
    }
    let s = GrepSearch::start(GrepOptions::new(d.path(), SearchQuery::plain("needle"))).unwrap();
    // Take one result, cancel, never drain the rest.
    let first = s.events().recv().unwrap();
    assert!(matches!(first, GrepEvent::File(_)));
    s.cancel();
    let t = Instant::now();
    let mut done = None;
    while let Ok(ev) = s.events().recv_timeout(Duration::from_secs(10)) {
        if let GrepEvent::Done(d) = ev {
            done = Some(d);
            break;
        }
    }
    let d = done.expect("Done event");
    assert!(d.cancelled);
    assert!(t.elapsed() < Duration::from_secs(5));
    assert!(d.files_matched < 3000);
}

#[test]
fn drop_with_full_channel_does_not_hang() {
    let d = tempdir().unwrap();
    for i in 0..2000 {
        w(d.path(), &format!("f{i}.txt"), b"needle\n");
    }
    let s = GrepSearch::start(GrepOptions::new(d.path(), SearchQuery::plain("needle"))).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let t = Instant::now();
    drop(s);
    assert!(t.elapsed() < Duration::from_secs(5));
}

#[test]
fn large_synthetic_tree_performance_sanity() {
    let d = tempdir().unwrap();
    let body = "fn main() {\n    println!(\"hello\");\n}\n// TODO: aguja\n".repeat(20);
    for i in 0..6000 {
        w(
            d.path(),
            &format!("p{}/q{}/f{}.rs", i % 20, i % 7, i),
            body.as_bytes(),
        );
    }
    let t = Instant::now();
    let (f, s) = run(GrepOptions::new(d.path(), SearchQuery::plain("aguja")));
    let el = t.elapsed();
    assert_eq!(f.len(), 6000);
    assert_eq!(s.matches, 6000 * 20);
    assert_eq!(s.files_scanned, 6000);
    assert!(el < Duration::from_secs(60), "took {el:?}");
    eprintln!("6000 files scanned in {el:?}");
}

// ---------------------------------------------------------------- replace

fn files_for(root: &Path, q: SearchQuery) -> Vec<ReplaceFile> {
    run(GrepOptions::new(root, q))
        .0
        .iter()
        .map(ReplaceFile::from)
        .collect()
}

fn ropts(root: &Path, q: SearchQuery, rep: &str, files: Vec<ReplaceFile>) -> ReplaceOptions {
    ReplaceOptions {
        root: root.to_path_buf(),
        query: q,
        replacement: rep.into(),
        files,
        backup: false,
        read_mode: ReadMode::default(),
    }
}

#[test]
fn replace_preserves_encoding_bom_and_eol() {
    let d = tempdir().unwrap();
    let u16 = utf16le("uno\r\ndos aguja\r\n", true);
    let u8bom = b"\xEF\xBB\xBFaguja\r\nx\r\n".to_vec();
    let w1252 = b"se\xF1or aguja\n".to_vec();
    w(d.path(), "u16.txt", &u16);
    w(d.path(), "u8bom.txt", &u8bom);
    w(d.path(), "w1252.txt", &w1252);
    w(d.path(), "lf.txt", b"aguja\naguja\n");
    let q = SearchQuery::plain("aguja");
    let files = files_for(d.path(), q.clone());
    assert_eq!(files.len(), 4);
    let (res, sum) = GrepReplace::start(ropts(d.path(), q, "ñu", files))
        .unwrap()
        .collect();
    assert_eq!(sum.files_replaced, 4, "{res:?}");
    assert_eq!(sum.replacements, 5);
    assert_eq!(
        fs::read(d.path().join("u16.txt")).unwrap(),
        utf16le("uno\r\ndos ñu\r\n", true)
    );
    assert_eq!(
        fs::read(d.path().join("u8bom.txt")).unwrap(),
        b"\xEF\xBB\xBF\xC3\xB1u\r\nx\r\n"
    );
    assert_eq!(
        fs::read(d.path().join("w1252.txt")).unwrap(),
        b"se\xF1or \xF1u\n"
    );
    assert_eq!(
        fs::read(d.path().join("lf.txt")).unwrap(),
        "ñu\nñu\n".as_bytes()
    );
    // No temp files left behind.
    let n = fs::read_dir(d.path()).unwrap().count();
    assert_eq!(n, 4);
}

#[test]
fn replace_refuses_changed_files_and_reports_per_file() {
    let d = tempdir().unwrap();
    w(d.path(), "a.txt", b"aguja 1\n");
    w(d.path(), "b.txt", b"aguja 2\n");
    let q = SearchQuery::plain("aguja");
    let files = files_for(d.path(), q.clone());
    // b.txt changes after the scan (same size, new mtime may or may not
    // differ, so also change the size).
    std::thread::sleep(Duration::from_millis(20));
    w(d.path(), "b.txt", b"aguja 2 and more\n");
    let (res, sum) = GrepReplace::start(ropts(d.path(), q, "X", files))
        .unwrap()
        .collect();
    assert_eq!((sum.files_replaced, sum.files_failed), (1, 1), "{res:?}");
    assert_eq!(fs::read(d.path().join("a.txt")).unwrap(), b"X 1\n");
    assert_eq!(
        fs::read(d.path().join("b.txt")).unwrap(),
        b"aguja 2 and more\n"
    );
    let failed = res
        .iter()
        .find(|(p, _)| p.ends_with("b.txt"))
        .map(|(_, o)| o.clone());
    assert!(matches!(failed, Some(ReplaceOutcome::Failed(m)) if m.contains("cambiado")));
}

#[test]
fn replace_never_touches_files_outside_the_folder() {
    let d = tempdir().unwrap();
    let inside = d.path().join("in");
    let outside = d.path().join("out");
    fs::create_dir_all(&inside).unwrap();
    fs::create_dir_all(&outside).unwrap();
    w(&inside, "a.txt", b"aguja\n");
    w(&outside, "evil.txt", b"aguja\n");
    let q = SearchQuery::plain("aguja");
    let mut files = files_for(&inside, q.clone());
    files.extend(files_for(&outside, q.clone()));
    // Also a `..` path escaping the root.
    files.push(ReplaceFile {
        path: inside.join("..").join("out").join("evil.txt"),
        ..files[1].clone()
    });
    let (_, sum) = GrepReplace::start(ropts(&inside, q, "X", files))
        .unwrap()
        .collect();
    assert_eq!((sum.files_replaced, sum.files_failed), (1, 2));
    assert_eq!(fs::read(outside.join("evil.txt")).unwrap(), b"aguja\n");
    assert_eq!(fs::read(inside.join("a.txt")).unwrap(), b"X\n");
}

#[test]
fn replace_backup_regex_groups_and_unencodable_text() {
    let d = tempdir().unwrap();
    w(d.path(), "a.txt", b"foo=1\nbar=2\n");
    w(d.path(), "l.txt", b"se\xF1or aguja\n");
    let q = SearchQuery::regex(r"(\w+)=(\d)");
    let files = files_for(d.path(), q.clone());
    let mut o = ropts(d.path(), q, "$2:$1", files);
    o.backup = true;
    let (res, sum) = GrepReplace::start(o).unwrap().collect();
    assert_eq!(sum.replacements, 2, "{res:?}");
    assert_eq!(fs::read(d.path().join("a.txt")).unwrap(), b"1:foo\n2:bar\n");
    assert_eq!(
        fs::read(d.path().join("a.txt.bak")).unwrap(),
        b"foo=1\nbar=2\n"
    );
    // Replacement with characters the file's encoding cannot hold: refused.
    let q = SearchQuery::plain("aguja");
    let files = files_for(d.path(), q.clone());
    let (res, sum) = GrepReplace::start(ropts(d.path(), q, "日本", files))
        .unwrap()
        .collect();
    assert_eq!(sum.files_failed, 1, "{res:?}");
    assert_eq!(
        fs::read(d.path().join("l.txt")).unwrap(),
        b"se\xF1or aguja\n"
    );
}

#[test]
fn replace_refuses_files_with_malformed_encoding() {
    let d = tempdir().unwrap();
    // UTF-16LE with BOM and an unpaired surrogate: opened with U+FFFD in
    // its place, so saving would lose the original code unit.
    let mut bad = utf16le("aguja ", true);
    bad.extend_from_slice(&[0x00, 0xD8, b'x', 0x00, b'\n', 0x00]);
    w(d.path(), "bad16.txt", &bad);
    w(d.path(), "good16.txt", &utf16le("aguja\n", true));
    let q = SearchQuery::plain("aguja");
    let files = files_for(d.path(), q.clone());
    assert_eq!(files.len(), 2);
    let (res, sum) = GrepReplace::start(ropts(d.path(), q, "X", files))
        .unwrap()
        .collect();
    assert_eq!((sum.files_replaced, sum.files_failed), (1, 1), "{res:?}");
    assert_eq!(fs::read(d.path().join("bad16.txt")).unwrap(), bad);
    let failed = res
        .iter()
        .find(|(p, _)| p.ends_with("bad16.txt"))
        .map(|(_, o)| o.clone());
    assert!(
        matches!(&failed, Some(ReplaceOutcome::Failed(m)) if m.contains("odificación con errores")),
        "{failed:?}"
    );
}

#[test]
fn replace_reports_symlinks() {
    let d = tempdir().unwrap();
    w(d.path(), "real.txt", b"aguja\n");
    let link = d.path().join("link.txt");
    #[cfg(windows)]
    let made = std::os::windows::fs::symlink_file(d.path().join("real.txt"), &link);
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(d.path().join("real.txt"), &link);
    if let Err(e) = made {
        // Creating symlinks needs Developer Mode / privilege on Windows.
        eprintln!("symlink not permitted here ({e}); nothing to check");
        return;
    }
    let q = SearchQuery::plain("aguja");
    let mut files = files_for(d.path(), q.clone());
    let md = fs::metadata(&link).unwrap();
    files.push(ReplaceFile {
        path: link.clone(),
        size: md.len(),
        modified: md.modified().ok(),
        count: 1,
    });
    let (res, sum) = GrepReplace::start(ropts(d.path(), q, "X", files))
        .unwrap()
        .collect();
    assert_eq!((sum.files_replaced, sum.files_failed), (1, 1), "{res:?}");
    let failed = res
        .iter()
        .find(|(p, _)| p.ends_with("link.txt"))
        .map(|(_, o)| o.clone());
    assert!(
        matches!(&failed, Some(ReplaceOutcome::Failed(m)) if m.contains("nlace simbólico: no se modifica")),
        "{failed:?}"
    );
}

#[test]
fn date_filters_keep_files_modified_in_the_range() {
    let d = tempdir().unwrap();
    w(d.path(), "old.txt", b"aguja\n");
    w(d.path(), "new.txt", b"aguja\n");
    let now = std::time::SystemTime::now();
    let day = Duration::from_secs(86_400);
    let f = fs::File::options()
        .write(true)
        .open(d.path().join("old.txt"))
        .unwrap();
    f.set_modified(now - day * 30).unwrap();
    drop(f);
    let mut o = GrepOptions::new(d.path(), SearchQuery::plain("aguja"));
    o.modified_after = Some(now - day);
    assert_eq!(names(&run(o).0, d.path()), ["new.txt"]);
    let mut o = GrepOptions::new(d.path(), SearchQuery::plain("aguja"));
    o.modified_before = Some(now - day * 10);
    assert_eq!(names(&run(o).0, d.path()), ["old.txt"]);
    let mut o = GrepOptions::new(d.path(), SearchQuery::plain("aguja"));
    o.modified_after = Some(now - day * 60);
    o.modified_before = Some(now + day);
    assert_eq!(run(o).0.len(), 2);
}
