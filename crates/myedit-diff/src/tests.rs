//! Correctness of whole comparisons: property tests that applying the
//! result to the left side gives the right side, the ignore options, the
//! streaming windows and the incremental re-comparison after edits.

use super::*;
use crate::algo::tests::Rng;
use myedit_core::Document;

fn lines_of(t: &[u8]) -> Vec<&[u8]> {
    split_lines(t)
}

/// Checks that `d` is a valid alignment of `a` -> `b`: the lines outside
/// the blocks pair up and are equal under `o`, and replacing every block
/// of `a` by the block of `b` gives `b` (with no options: byte for byte).
fn check_valid(d: &Diff, a: &[u8], b: &[u8], o: &DiffOptions) {
    let la = lines_of(a);
    let lb = lines_of(b);
    assert_eq!(d.lines(Side::Left), la.len() as u64, "left line count");
    assert_eq!(d.lines(Side::Right), lb.len() as u64, "right line count");
    let key = |l: &[u8]| {
        let c = strip_eol(l);
        hash_line(o, c, &l[c.len()..])
    };
    let mut rebuilt: Vec<u8> = Vec::new();
    let (mut pa, mut pb) = (0usize, 0usize);
    let eq = |a0: usize, a1: usize, b0: usize, b1: usize, rebuilt: &mut Vec<u8>| {
        let xa: Vec<u64> = la[a0..a1]
            .iter()
            .map(|l| key(l))
            .filter(|k| !(o.ignore_blank_lines && k.1))
            .map(|k| k.0)
            .collect();
        let xb: Vec<u64> = lb[b0..b1]
            .iter()
            .map(|l| key(l))
            .filter(|k| !(o.ignore_blank_lines && k.1))
            .map(|k| k.0)
            .collect();
        assert_eq!(xa, xb, "equal stretch {a0}..{a1} / {b0}..{b1} differs");
        rebuilt.extend_from_slice(&lb[b0..b1].concat());
    };
    for h in d.hunks() {
        let (l, r) = (
            h.left.start as usize..h.left.end as usize,
            h.right.start as usize..h.right.end as usize,
        );
        assert!(l.start >= pa && r.start >= pb, "blocks out of order");
        eq(pa, l.start, pb, r.start, &mut rebuilt);
        rebuilt.extend_from_slice(&lb[r.clone()].concat());
        pa = l.end;
        pb = r.end;
    }
    eq(pa, la.len(), pb, lb.len(), &mut rebuilt);
    if *o == DiffOptions::default() {
        assert_eq!(rebuilt, b);
    }
}

fn full(a: &[u8], b: &[u8], o: &DiffOptions) -> Diff {
    diff_sources(&a, &b, o, &Control::default()).unwrap().0
}

fn random_text(r: &mut Rng, lines: usize, alpha: u64) -> Vec<u8> {
    let mut t = Vec::new();
    for _ in 0..lines {
        let w = r.below(alpha);
        t.extend_from_slice(format!("line {w}").as_bytes());
        match r.below(10) {
            0 => t.extend_from_slice(b"\r\n"),
            1 => t.extend_from_slice(b"  \n"),
            2 => t.extend_from_slice(b"\n\n"),
            _ => t.push(b'\n'),
        }
    }
    if r.below(2) == 0 {
        t.extend_from_slice(b"tail");
    }
    t
}

fn mutate(r: &mut Rng, t: &[u8], alpha: u64) -> Vec<u8> {
    let mut ls: Vec<Vec<u8>> = lines_of(t).iter().map(|l| l.to_vec()).collect();
    for _ in 0..r.below(12) {
        let p = r.below(ls.len() as u64 + 1) as usize;
        match r.below(4) {
            0 => ls.insert(
                p.min(ls.len() - 1),
                format!("new {}\n", r.below(alpha)).into_bytes(),
            ),
            1 if ls.len() > 1 && p < ls.len() - 1 => {
                ls.remove(p);
            }
            2 if p < ls.len() - 1 => ls[p] = format!("CHG {}\n", r.below(alpha)).into_bytes(),
            _ if p < ls.len() - 1 => {
                // A whole run inserted (exercises growing windows).
                let n = r.below(600) as usize;
                for k in 0..n {
                    ls.insert(p, format!("run {k}\n").into_bytes());
                }
            }
            _ => {}
        }
    }
    ls.concat()
}

#[test]
fn property_applying_the_diff_gives_the_right_side() {
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    let opts = [
        DiffOptions::default(),
        DiffOptions {
            ignore_case: true,
            whitespace: Whitespace::Amount,
            ..Default::default()
        },
        DiffOptions {
            ignore_eol: true,
            whitespace: Whitespace::LeadingTrailing,
            ..Default::default()
        },
        DiffOptions {
            ignore_blank_lines: true,
            whitespace: Whitespace::All,
            ..Default::default()
        },
    ];
    for round in 0..120 {
        let n = r.below(if round % 10 == 0 { 3000 } else { 120 }) as usize;
        let alpha = 2 + r.below(400);
        let a = random_text(&mut r, n, alpha);
        let b = if r.below(5) == 0 {
            let n2 = r.below(100) as usize;
            random_text(&mut r, n2, alpha)
        } else {
            mutate(&mut r, &a, alpha)
        };
        for o in &opts {
            let d = full(&a, &b, o);
            check_valid(&d, &a, &b, o);
            let rb = diff_bytes(&a, true, &b, true, o);
            check_valid(&Diff::new(rb, d_lines(&a, &b)), &a, &b, o);
        }
    }
}

fn d_lines(a: &[u8], b: &[u8]) -> [u64; 2] {
    [lines_of(a).len() as u64, lines_of(b).len() as u64]
}

#[test]
fn simple_results_are_minimal() {
    let o = DiffOptions::default();
    let d = full(b"a\nb\nc\n", b"a\nB\nc\n", &o);
    assert_eq!(
        d.hunks(),
        &[Hunk {
            left: 1..2,
            right: 1..2
        }]
    );
    let d = full(b"a\nc\n", b"a\nb\nc\n", &o);
    assert_eq!(
        d.hunks(),
        &[Hunk {
            left: 1..1,
            right: 1..2
        }]
    );
    assert!(full(b"same\n", b"same\n", &o).is_identical());
    assert!(full(b"", b"", &o).is_identical());
    let d = full(b"", b"x", &o);
    assert_eq!(d.hunks().len(), 1);
}

#[test]
fn ignore_options() {
    let d = DiffOptions::default();
    let t = |a: &str, b: &str, o: DiffOptions| full(a.as_bytes(), b.as_bytes(), &o).is_identical();
    assert!(!t("Hola\n", "hola\n", d));
    assert!(t(
        "Hola\n",
        "hOLA\n",
        DiffOptions {
            ignore_case: true,
            ..d
        }
    ));
    assert!(!t("a b\n", "ab\n", d));
    assert!(t(
        "a b\n",
        "ab\n",
        DiffOptions {
            whitespace: Whitespace::All,
            ..d
        }
    ));
    assert!(t(
        "  a b  \n",
        "a b\n",
        DiffOptions {
            whitespace: Whitespace::LeadingTrailing,
            ..d
        }
    ));
    assert!(t(
        "a    b\n",
        "a b\n",
        DiffOptions {
            whitespace: Whitespace::Amount,
            ..d
        }
    ));
    assert!(!t("x\r\ny\r\n", "x\ny\n", d));
    assert!(t(
        "x\r\ny\r\n",
        "x\ny\n",
        DiffOptions {
            ignore_eol: true,
            ..d
        }
    ));
    let blank = DiffOptions {
        ignore_blank_lines: true,
        ..d
    };
    assert!(t("a\n\n\nb\n", "a\nb\n", blank));
    let dd = full(b"a\n\nb\nc\n", b"a\nb\nX\n\n", &blank);
    assert_eq!(dd.hunks().len(), 1, "{:?}", dd.hunks());
    assert_eq!(dd.hunks()[0].left, 3..4);
    assert_eq!(dd.hunks()[0].right, 2..3);
    // Blocks stay aligned with blank lines on one side only (the
    // ignored blank lines get filler rows at the end of their stretch).
    let rm = RowMap::new(&dd);
    assert_eq!(
        rm.row_of_line(Side::Left, 3),
        rm.row_of_line(Side::Right, 2)
    );
    assert_eq!(rm.fillers_before(Side::Right, 2), 1);
}

#[test]
fn row_map_aligns_blocks() {
    let o = DiffOptions::default();
    let a = b"1\n2\n3\n4\n5\n";
    let b = b"1\nx\ny\n3\n5\nz\n";
    let d = full(a, b, &o);
    let rm = RowMap::new(&d);
    // Equal lines share their row.
    assert_eq!(
        rm.row_of_line(Side::Left, 0),
        rm.row_of_line(Side::Right, 0)
    );
    assert_eq!(
        rm.row_of_line(Side::Left, 2),
        rm.row_of_line(Side::Right, 3)
    );
    assert_eq!(
        rm.row_of_line(Side::Left, 4),
        rm.row_of_line(Side::Right, 4)
    );
    assert_eq!(
        rm.total_rows(),
        d.lines(Side::Left)
            + (0..=d.lines(Side::Left))
                .map(|l| rm.fillers_before(Side::Left, l))
                .sum::<u64>()
    );
    for s in [Side::Left, Side::Right] {
        // pos_of_row inverts row_of_line, fillers come right above.
        for line in 0..d.lines(s) {
            let row = rm.row_of_line(s, line);
            assert_eq!(rm.pos_of_row(s, row), (line, 0));
            let f = rm.fillers_before(s, line);
            for k in 1..=f {
                assert_eq!(rm.pos_of_row(s, row - k), (line, k));
            }
        }
    }
    assert_eq!(rm.next_hunk(0), Some(0));
    assert_eq!(rm.prev_hunk(rm.total_rows()), Some(d.hunks().len() - 1));
}

#[test]
fn streaming_windows_and_big_insertions() {
    let o = DiffOptions::default();
    let mut a = String::new();
    for i in 0..20_000 {
        a += &format!("row {i}\n");
    }
    let mut b = String::new();
    for i in 0..20_000 {
        if i == 5000 {
            for k in 0..7000 {
                b += &format!("inserted {k}\n");
            }
        }
        if i % 4000 == 7 {
            b += "changed\n";
            continue;
        }
        b += &format!("row {i}\n");
    }
    let (d, st) = diff_sources(&a.as_bytes(), &b.as_bytes(), &o, &Control::default()).unwrap();
    check_valid(&d, a.as_bytes(), b.as_bytes(), &o);
    assert_eq!(d.hunks().len(), 6, "{:?}", d.hunks());
    assert!(d
        .hunks()
        .iter()
        .any(|h| h.right.end - h.right.start == 7000));
    assert_eq!(st.coarse, 0);
}

#[test]
fn cancel_stops() {
    let ctl = Control::default();
    ctl.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    let a = vec![b'a'; 4 << 20];
    assert!(diff_sources(&&a[..], &&a[..], &DiffOptions::default(), &ctl).is_none());
}

#[test]
fn snapshot_sources_match_documents() {
    let mut da = Document::from_text("uno\ndos\r\ntres\n");
    let mut db = Document::from_text("uno\nDOS\r\ntres\ncuatro");
    let (sa, sb) = (da.snapshot(), db.snapshot());
    let (d, _) = diff_sources(&sa, &sb, &DiffOptions::default(), &Control::default()).unwrap();
    assert_eq!(d.lines(Side::Left), da.line_count().known);
    assert_eq!(d.lines(Side::Right), db.line_count().known);
    assert_eq!(d.hunks().len(), 2);
}

fn doc_bytes(d: &Document) -> Vec<u8> {
    d.bytes(0..d.byte_len()).into_owned()
}

/// Re-compares the dirty blocks of `d` from the documents' text.
fn resolve_all(d: &mut Diff, a: &Document, b: &Document, o: &DiffOptions) {
    let off = |doc: &Document, l: u64| doc.offset_of_line(l).unwrap_or(doc.byte_len());
    while let Some(h) = d.dirty() {
        let ta = a.bytes(off(a, h.left.start)..off(a, h.left.end));
        let tb = b.bytes(off(b, h.right.start)..off(b, h.right.end));
        let ea = h.left.end >= a.line_count().known;
        let eb = h.right.end >= b.line_count().known;
        let found = diff_bytes(&ta, ea, &tb, eb, o)
            .into_iter()
            .map(|x| Hunk {
                left: x.left.start + h.left.start..x.left.end + h.left.start,
                right: x.right.start + h.right.start..x.right.end + h.right.start,
            })
            .collect();
        d.resolve(&h, found);
    }
}

#[test]
fn incremental_rediff_follows_random_edits() {
    let mut r = Rng(0x0dd_ba11_cafe);
    let o = DiffOptions::default();
    for _ in 0..60 {
        let ta = random_text(&mut r, 60, 20);
        let tb = mutate(&mut r, &ta, 20);
        let mut a = Document::from_text(std::str::from_utf8(&ta).unwrap());
        let mut b = Document::from_text(std::str::from_utf8(&tb).unwrap());
        let mut d = full(&ta, &tb, &o);
        for _ in 0..15 {
            let (doc, side) = if r.below(2) == 0 {
                (&mut a, Side::Left)
            } else {
                (&mut b, Side::Right)
            };
            let v = doc.version();
            let len = doc.byte_len();
            let p = r.below(len + 1);
            let p = (0..=p)
                .rev()
                .find(|&x| doc.is_char_boundary(x))
                .unwrap_or(0);
            match r.below(3) {
                0 => doc
                    .insert(p, ["x", "\n", "line 3\n", "a\nb\n"][r.below(4) as usize])
                    .unwrap(),
                1 => {
                    let e = (p + r.below(12)).min(len);
                    let e = (e..=len).find(|&x| doc.is_char_boundary(x)).unwrap_or(len);
                    doc.delete(p..e).unwrap()
                }
                _ => {
                    doc.undo();
                }
            }
            match doc.line_changes_since(v) {
                Some(ds) => {
                    for dl in &ds {
                        d.apply_line_delta(side, dl);
                    }
                }
                None => {
                    d = full(&doc_bytes(&a), &doc_bytes(&b), &o);
                }
            }
            resolve_all(&mut d, &a, &b, &o);
            check_valid(&d, &doc_bytes(&a), &doc_bytes(&b), &o);
        }
    }
}

#[test]
fn reports() {
    let o = DiffOptions::default();
    let a = b"one\ntwo\nthree\nfour\n";
    let b = b"one\n2\nthree\nfour\nfive";
    let d = full(a, b, &o);
    let la = lines_of(a);
    let lb = lines_of(b);
    let (u, cut) = report::unified("a.txt", "b.txt", &d, &la, &lb, 3, 1 << 20);
    assert!(!cut);
    assert_eq!(
        u,
        "--- a.txt\n+++ b.txt\n@@ -1,4 +1,5 @@\n one\n-two\n+2\n three\n four\n+five\n\\ No newline at end of file\n"
    );
    let (h, _) = report::html("a.txt", "b.txt", &d, &o, &la, &lb, 3, 1 << 20);
    assert!(h.contains("<mark>two</mark>") || h.contains("<mark>"));
    assert!(h.contains("a.txt ↔ b.txt"));
    let (_, cut) = report::unified("a", "b", &d, &la, &lb, 3, 0);
    assert!(cut);
}

#[test]
fn pathological_inputs_fall_back_to_blocks() {
    // Nothing in common and more lines than the largest window: committed
    // as replaced blocks, memory bounded, still a valid result.
    let n = MAX_WINDOW + 50_000;
    let mut a = Vec::with_capacity(n * 9);
    let mut b = Vec::with_capacity(n * 9);
    for i in 0..n {
        a.extend_from_slice(format!("a{i}\n").as_bytes());
        b.extend_from_slice(format!("b{i}\n").as_bytes());
    }
    let (d, st) = diff_sources(
        &&a[..],
        &&b[..],
        &DiffOptions::default(),
        &Control::default(),
    )
    .unwrap();
    assert!(st.coarse >= 1);
    check_valid(&d, &a, &b, &DiffOptions::default());
}
