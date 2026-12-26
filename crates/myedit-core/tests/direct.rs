//! Unbuffered ("direct") bulk reads must give exactly the same results as
//! reading through the mapping: indexing, search, replace, save and bulk
//! byte reads, on pristine and edited documents.

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use myedit_core::{Document, OpenOptions, ReadMode, SaveOptions, SearchQuery};

mod common;

fn temp_dir(name: &str) -> common::TempDir {
    common::TempDir::new(name)
}

/// ~`len` bytes of text with `\n`, `\r\n` and lone `\r` terminators,
/// multibyte characters, CRLF pairs straddling every 4 MiB boundary (the
/// index segment size) and a needle at the very end.
fn make(len: usize) -> Vec<u8> {
    const WORDS: [&str; 8] = [
        "lorem", "ipsum", "dolor", "sit", "amet", "café", "€uro", "x",
    ];
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    let mut rnd = |n: u64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % n
    };
    let mut v = Vec::with_capacity(len + 64);
    let mut i = 0u64;
    while v.len() < len {
        v.extend_from_slice(format!("{i:07} ").as_bytes());
        for _ in 0..rnd(30) {
            v.extend_from_slice(WORDS[rnd(8) as usize].as_bytes());
            v.push(b' ');
        }
        v.extend_from_slice(match rnd(10) {
            0 => b"\r",
            1..=3 => b"\r\n",
            _ => b"\n",
        });
        i += 1;
    }
    let mut b = 4 << 20;
    while b + 1 < v.len() {
        v[b - 1] = b'\r';
        v[b] = b'\n';
        b += 4 << 20;
    }
    v.extend_from_slice(b"NEEDLE-AT-THE-END");
    v
}

fn open(p: &Path, read_mode: ReadMode) -> Document {
    let opts = OpenOptions {
        read_mode,
        ..OpenOptions::default()
    };
    let mut d = Document::open_with(p, &opts).unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    while !d.line_count().complete {
        d.poll();
        assert!(Instant::now() < deadline, "indexing timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
    d
}

fn naive_lines(data: &[u8]) -> u64 {
    let mut n = 1;
    for i in 0..data.len() {
        if data[i] == b'\n' || (data[i] == b'\r' && data.get(i + 1) != Some(&b'\n')) {
            n += 1;
        }
    }
    n
}

fn all_hits(d: &mut Document, q: &SearchQuery) -> Vec<std::ops::Range<u64>> {
    let m = q.compile().unwrap();
    let mut fa = d.find_all(&m, None);
    fa.join();
    fa.hits(0..fa.len())
        .into_iter()
        .map(|h| h.range())
        .collect()
}

fn queries() -> Vec<SearchQuery> {
    vec![
        SearchQuery::plain("lorem"),
        SearchQuery::plain("NEEDLE-AT-THE-END"),
        SearchQuery::plain("café").case_insensitive(),
        SearchQuery::plain("sit").whole_word(),
        SearchQuery::regex(r"\d{6}7 "),
        SearchQuery::regex(r"€uro x"),
    ]
}

fn compare(a: &mut Document, b: &mut Document, what: &str) {
    assert_eq!(a.byte_len(), b.byte_len(), "{what}");
    assert_eq!(a.line_count(), b.line_count(), "{what}");
    let lines = a.line_count().known;
    for n in (0..lines)
        .step_by((lines / 997).max(1) as usize)
        .chain([lines - 1])
    {
        assert_eq!(a.line(n), b.line(n), "{what}: line {n}");
    }
    for q in queries() {
        let (ha, hb) = (all_hits(a, &q), all_hits(b, &q));
        assert!(!ha.is_empty(), "{what}: {q:?} finds something");
        assert_eq!(ha, hb, "{what}: find all {q:?}");
        let m = q.compile().unwrap();
        let len = a.byte_len();
        for from in [0, 1, len / 3, len / 2 + 7, len - 30, len] {
            assert_eq!(
                a.find_next(&m, from),
                b.find_next(&m, from),
                "{what}: {q:?} next {from}"
            );
            assert_eq!(
                a.find_prev(&m, from),
                b.find_prev(&m, from),
                "{what}: {q:?} prev {from}"
            );
        }
    }
    let (sa, sb) = (a.snapshot(), b.snapshot());
    let len = sa.len();
    for r in [
        0..len,
        1..(9 << 20),
        (4 << 20) - 5..(8 << 20) + 3,
        len - (3 << 20)..len,
        len / 2..len / 2 + 100,
    ] {
        assert!(
            sa.bytes(r.clone()) == sb.bytes(r.clone()),
            "{what}: bytes {r:?}"
        );
    }
}

#[test]
fn uncached_bulk_reads_match_cached_reads() {
    let dir = temp_dir("direct");
    let p = dir.join("big.txt");
    let data = make(21 << 20);
    fs::write(&p, &data).unwrap();

    let mut a = open(&p, ReadMode::Cached);
    let mut b = open(&p, ReadMode::Uncached);
    assert!(!a.direct_reads());
    assert!(b.direct_reads());
    assert_eq!(b.line_count().known, naive_lines(&data));
    let lorem = memchr::memmem::find_iter(&data, b"lorem").count();
    assert_eq!(all_hits(&mut b, &SearchQuery::plain("lorem")).len(), lorem);
    compare(&mut a, &mut b, "pristine");

    // Edits split the original into pieces mixed with edit buffers: bulk
    // reads then span several pieces.
    for d in [&mut a, &mut b] {
        let len = d.byte_len();
        for k in 1..40u64 {
            let mut at = (len / 41 * k + k * 7919).min(d.byte_len());
            while !d.is_char_boundary(at) {
                at -= 1;
            }
            d.insert(at, "lorem €uro x NEEDLE-AT-THE-END\r").unwrap();
        }
        let mut at = (4 << 20) - 2;
        while !d.is_char_boundary(at) {
            at -= 1;
        }
        d.delete(at..at + 3).unwrap();
    }
    compare(&mut a, &mut b, "edited");

    // Replace all, then save both and compare the files.
    let m = SearchQuery::regex(r"lorem|ipsum").compile().unwrap();
    let na = a.replace_all(&m, "LOREM-lorem").unwrap();
    let nb = b.replace_all(&m, "LOREM-lorem").unwrap();
    assert_eq!(na, nb);
    compare(&mut a, &mut b, "replaced");
    let (pa, pb) = (dir.join("a.txt"), dir.join("b.txt"));
    a.save_as_blocking(&pa, SaveOptions::default()).unwrap();
    b.save_as_blocking(&pb, SaveOptions::default()).unwrap();
    assert!(fs::read(&pa).unwrap() == fs::read(&pb).unwrap());
    // Saving over the open file itself (renamed over the mapped original).
    b.insert(0, "first line\n").unwrap();
    b.save_as_blocking(&p, SaveOptions::default()).unwrap();
    let saved = fs::read(&p).unwrap();
    assert!(saved.starts_with(b"first line\n"));
    assert_eq!(saved.len() as u64, b.byte_len());
    drop((a, b));
}

#[test]
fn auto_mode_keeps_small_files_cached() {
    let dir = temp_dir("direct-auto");
    let p = dir.join("small.txt");
    fs::write(&p, make(1 << 20)).unwrap();
    let d = open(&p, ReadMode::Auto);
    assert!(!d.direct_reads());
    drop(d);
}

fn wait_ready(d: &mut Document) {
    let deadline = Instant::now() + Duration::from_secs(120);
    while d.load_state() != myedit_core::LoadState::Ready || !d.line_count().complete {
        d.poll();
        assert!(Instant::now() < deadline, "loading timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Transcoded (UTF-16) files and local copies are read from temp files we
/// still hold open for writing: unbuffered reads must work on them too.
#[test]
fn transcoded_files_and_local_copies_read_uncached() {
    let dir = temp_dir("direct-temp");
    let line = "Ünïcödé línea de prueba €\r\n";
    let n = 400_000u64;
    let p = dir.join("utf16.txt");
    let mut bytes = myedit_core::Encoding::Utf16Le.bom().to_vec();
    for _ in 0..n {
        for u in line.encode_utf16() {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
    }
    assert!(bytes.len() as u64 > myedit_core::INLINE_TRANSCODE_LIMIT);
    fs::write(&p, &bytes).unwrap();
    for read_mode in [ReadMode::Uncached, ReadMode::Cached] {
        let opts = OpenOptions {
            read_mode,
            ..OpenOptions::default()
        };
        let mut d = Document::open_with(&p, &opts).unwrap();
        wait_ready(&mut d);
        assert_eq!(d.direct_reads(), read_mode == ReadMode::Uncached);
        assert_eq!(d.line_count().known, n + 1);
        assert_eq!(d.line(n - 1).as_deref(), Some(line.trim_end()));
        assert_eq!(
            all_hits(&mut d, &SearchQuery::plain("€\r\nÜ")).len() as u64,
            n - 1
        );
        // Saved back unchanged in UTF-16 (read uncached, written unbuffered).
        let q = dir.join("utf16-saved.txt");
        d.save_as_blocking(&q, SaveOptions::default()).unwrap();
        assert!(fs::read(&q).unwrap() == bytes);
    }

    let p = dir.join("local.txt");
    let line = "local copy line 0123456789\n";
    let n = myedit_core::LOCAL_MEMORY_LIMIT / line.len() as u64 + 1000;
    fs::write(&p, line.repeat(n as usize)).unwrap();
    let opts = OpenOptions {
        read_mode: ReadMode::Uncached,
        force_local_copy: true,
        ..OpenOptions::default()
    };
    let mut d = Document::open_with(&p, &opts).unwrap();
    wait_ready(&mut d);
    assert!(d.is_local_copy());
    assert!(d.direct_reads());
    assert_eq!(d.line_count().known, n + 1);
    assert_eq!(d.line(n - 1).as_deref(), Some(line.trim_end()));
    drop(d);
}

/// Saves of an uncached document go through the unbuffered writer: odd
/// sizes around the sector and block sizes, with and without BOM, in UTF-8
/// and UTF-16, must give exactly the expected bytes.
#[test]
fn unbuffered_saves_round_trip() {
    use myedit_core::Encoding;
    let dir = temp_dir("direct-save");
    let mb16 = 16usize << 20;
    for len in [0, 1, 4095, 4096, 4097, mb16 - 1, mb16, mb16 + 1] {
        let text: Vec<u8> = (0..len)
            .map(|i| match i % 61 {
                60 => b'\n',
                k => b'a' + (k % 26) as u8,
            })
            .collect();
        let p = dir.join(format!("s{len}.txt"));
        fs::write(&p, &text).unwrap();
        let mut d = open(&p, ReadMode::Uncached);
        assert_eq!(d.direct_reads(), len > 0);
        let utf16: Vec<u8> = text.iter().flat_map(|&b| [b, 0]).collect();
        let cases: [(Encoding, bool, Vec<u8>); 3] = [
            (Encoding::Utf8, false, text.clone()),
            (Encoding::Utf8, true, [&b"\xEF\xBB\xBF"[..], &text].concat()),
            (Encoding::Utf16Le, true, [&b"\xFF\xFE"[..], &utf16].concat()),
        ];
        for (k, (enc, bom, want)) in cases.into_iter().enumerate() {
            let q = dir.join(format!("s{len}-{k}.txt"));
            let opts = SaveOptions {
                encoding: Some(enc),
                bom: Some(bom),
                ..Default::default()
            };
            d.save_as_blocking(&q, opts).unwrap();
            let got = fs::read(&q).unwrap();
            assert_eq!(got.len(), want.len(), "size {len} case {k}");
            assert!(got == want, "content {len} case {k}");
            let _ = fs::remove_file(&q);
        }
        drop(d);
        let _ = fs::remove_file(&p);
    }
}

/// Thousands of small edits over the original: every bulk pass (index,
/// find all, replace, save) gives the same results as the cached path.
#[test]
fn many_small_edits_match_cached_reads() {
    let dir = temp_dir("direct-edits");
    let p = dir.join("edits.txt");
    let data = make(18 << 20);
    fs::write(&p, &data).unwrap();
    let mut a = open(&p, ReadMode::Cached);
    let mut b = open(&p, ReadMode::Uncached);
    let m = SearchQuery::plain("dolor").compile().unwrap();
    let na = a.replace_all(&m, "D").unwrap();
    assert_eq!(b.replace_all(&m, "D").unwrap(), na);
    assert!(na > 10_000, "{na}");
    compare(&mut a, &mut b, "many edits");
    let (pa, pb) = (dir.join("a.txt"), dir.join("b.txt"));
    a.save_as_blocking(&pa, SaveOptions::default()).unwrap();
    b.save_as_blocking(&pb, SaveOptions::default()).unwrap();
    assert!(fs::read(&pa).unwrap() == fs::read(&pb).unwrap());
    drop((a, b));
}
