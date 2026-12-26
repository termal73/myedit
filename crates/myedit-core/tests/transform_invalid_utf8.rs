//! Transformations never rewrite bytes that are not UTF-8: one policy for
//! the inline and streaming paths (invalid lines are left unchanged and
//! counted), sorting and de-duplication refuse.

use std::fs;
use std::path::PathBuf;

use myedit_core::transform::apply::apply_with_limit;
use myedit_core::transform::{transform_commands, Ctx, TransformCommand};
use myedit_core::Document;

fn cmd(id: &str) -> TransformCommand {
    transform_commands()
        .into_iter()
        .find(|c| c.id == id)
        .unwrap()
}

fn write(name: &str, bytes: &[u8]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("myedit-invalid-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    fs::write(&p, bytes).unwrap();
    p
}

fn open(p: &PathBuf) -> Document {
    // Forced UTF-8: a short file with a stray byte would be detected as
    // Windows-1252.
    let o = myedit_core::OpenOptions {
        encoding: Some(myedit_core::Encoding::Utf8),
        ..Default::default()
    };
    let mut d = Document::open_with(p, &o).unwrap();
    while !d.line_count().complete {
        d.poll();
        std::thread::yield_now();
    }
    assert_eq!(d.encoding(), myedit_core::Encoding::Utf8);
    d
}

fn all(d: &Document) -> Vec<u8> {
    d.chunks(0..d.byte_len()).flat_map(|c| c.to_vec()).collect()
}

/// Valid UTF-8 head (detected as UTF-8), one stray byte near the end.
fn sample() -> Vec<u8> {
    let mut b = "héllo world\n".repeat(2000).into_bytes();
    b.extend_from_slice(b"caf\xe9 x\nlast\n");
    b
}

#[test]
fn inline_and_streamed_keep_invalid_lines_byte_for_byte() {
    let src = sample();
    let mut want = "HÉLLO WORLD\n".repeat(2000).into_bytes();
    want.extend_from_slice(b"caf\xe9 x\nLAST\n");
    let p = write("upper.txt", &src);
    for limit in [u64::MAX, 0] {
        let mut d = open(&p);
        let len = d.byte_len();
        let o = apply_with_limit(
            &mut d,
            0..len,
            &cmd("convert.upper"),
            &Ctx::default(),
            limit,
        )
        .unwrap();
        let after = all(&d);
        assert!(
            !after.windows(3).any(|w| w == [0xef, 0xbf, 0xbd]),
            "no U+FFFD written (limit {limit})"
        );
        assert!(after == want, "limit {limit}");
        assert!(o.changed);
        assert_eq!(o.invalid_lines, 1, "limit {limit}");
        d.undo();
        assert!(all(&d) == src, "undo restores (limit {limit})");
    }
    // Whole document from a bare caret: inline and streaming paths.
    for limit in [u64::MAX, 0] {
        let mut d = open(&p);
        let o = apply_with_limit(
            &mut d,
            0..0,
            &cmd("edit.trim_trailing"),
            &Ctx::default(),
            limit,
        )
        .unwrap();
        assert!(all(&d) == src);
        assert!(!o.changed);
        assert_eq!(o.invalid_lines, 1, "limit {limit}");
    }
}

#[test]
fn partial_selection_with_an_invalid_byte() {
    let p = write("sel.txt", b"ab\xff cd\nef gh\n");
    let mut d = open(&p);
    let o = apply_with_limit(
        &mut d,
        1..10,
        &cmd("convert.upper"),
        &Ctx::default(),
        u64::MAX,
    )
    .unwrap();
    assert_eq!(all(&d), b"ab\xff cd\nEF gh\n");
    assert_eq!(o.invalid_lines, 1);
    assert_eq!(o.range, 1..10);
}

#[test]
fn stateful_rewriters_see_invalid_lines() {
    // Blank, invalid, blank: the invalid line separates the blank lines.
    let p = write("blank.txt", b"a\n\n\nx\xff\n\n\nb\n");
    for limit in [u64::MAX, 0] {
        let mut d = open(&p);
        let o = apply_with_limit(
            &mut d,
            0..0,
            &cmd("edit.collapse_blank_lines"),
            &Ctx::default(),
            limit,
        )
        .unwrap();
        assert_eq!(all(&d), b"a\n\nx\xff\n\nb\n", "limit {limit}");
        assert_eq!(o.invalid_lines, 1);
    }
}

#[test]
fn sort_dedupe_and_moves_refuse_invalid_lines() {
    let src = b"b\nz\xff\na\na\n".to_vec();
    let p = write("sort.txt", &src);
    for id in [
        "sort.asc",
        "sort.unique",
        "sort.dedupe_adjacent",
        "sort.dedupe_global",
        "sort.unique_count",
    ] {
        for limit in [u64::MAX, 0] {
            let mut d = open(&p);
            let e = apply_with_limit(&mut d, 0..0, &cmd(id), &Ctx::default(), limit);
            let e = e.expect_err(id);
            if !(id == "sort.unique_count" && limit == 0) {
                assert!(e.0.contains("no UTF-8"), "{id} limit {limit}: {e}");
            }
            assert!(all(&d) == src, "{id}");
            assert!(!d.can_undo(), "{id}");
        }
    }
    let mut d = open(&p);
    let e = apply_with_limit(&mut d, 2..2, &cmd("edit.move_line_up"), &Ctx::default(), 0);
    assert!(e.expect_err("move").0.contains("no UTF-8"));
    assert!(all(&d) == src);
}
