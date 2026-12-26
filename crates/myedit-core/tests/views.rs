//! Core support for several views of one document (position mapping) and
//! for the hex view (raw byte editing, binary open of huge files).

mod common;

use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::time::Instant;

use common::TempDir;
use myedit_core::{Document, EditSpan, LoadState, OpenOptions};

fn bytes(d: &Document) -> Vec<u8> {
    d.chunks(0..d.byte_len()).flat_map(|c| c.to_vec()).collect()
}

#[test]
fn delta_maps_before_inside_and_after() {
    let d = EditSpan::new(10, 4, 2);
    assert_eq!(d.map(3, false), 3);
    assert_eq!(d.map(10, true), 10, "start of a replaced range stays");
    assert_eq!(
        d.map(12, false),
        12,
        "inside the removed bytes: end of the new text"
    );
    assert_eq!(d.map(14, false), 12);
    assert_eq!(d.map(20, true), 18);
    let ins = EditSpan::new(5, 0, 3);
    assert_eq!(ins.map(5, false), 5, "a caret stays before inserted text");
    assert_eq!(ins.map(5, true), 8, "a selection start stays after it");
}

/// Maps `offs` (`true`: the start of a selection) since `since`.
fn map(d: &Document, since: u64, offs: &[(u64, bool)]) -> Option<Vec<u64>> {
    let mut v = offs.to_vec();
    d.map_offsets_since(since, &mut v)
        .then(|| v.into_iter().map(|(o, _)| o).collect())
}

#[test]
fn offsets_follow_edits_undo_and_redo() {
    let mut d = Document::from_text("uno dos tres\ncuatro\n");
    let v0 = d.version();
    // A second view: "tres" selected (8..12) and a caret before "cuatro".
    d.insert(0, "cero ").unwrap();
    d.delete(9..13).unwrap(); // "dos " (after the insert)
    let m = map(&d, v0, &[(8, true), (12, false), (13, false)]).unwrap();
    assert_eq!(m, [9, 13, 14]);
    assert_eq!(&d.text(9..13), "tres");
    // Undo both: back where they were (the selection does not swallow the
    // re-inserted "dos " just before it).
    let v1 = d.version();
    d.undo();
    d.undo();
    let m = map(&d, v1, &[(9, true), (13, false), (14, false)]).unwrap();
    assert_eq!(m, [8, 12, 13]);
    let v2 = d.version();
    d.redo();
    let m = map(&d, v2, &[(8, true), (12, false), (13, false)]).unwrap();
    assert_eq!(m, [13, 17, 18]);
    // Nothing changed: identity; a future version is unknown.
    assert_eq!(map(&d, d.version(), &[(5, false)]), Some(vec![5]));
    assert_eq!(map(&d, d.version() + 1, &[(5, false)]), None);
}

#[test]
fn batch_edits_map_like_sequential_ones() {
    let text = "a\n".repeat(300);
    let mut d = Document::from_text(&text);
    let v0 = d.version();
    // Enough carets for the spliced (one tree swap) path.
    let edits: Vec<(std::ops::Range<u64>, &str)> =
        (0..300u64).map(|i| (i * 2..i * 2 + 1, "xy")).collect();
    d.apply_edits(&edits).unwrap();
    let m = map(
        &d,
        v0,
        &[(0, false), (2, false), (598, false), (599, false)],
    )
    .unwrap();
    assert_eq!(m, [0, 3, 897, 899]);
    assert_eq!(&d.text(897..899), "xy");
}

#[test]
fn bulk_changes_are_reported_unknown() {
    let mut d = Document::from_text("aaa aaa aaa");
    let v0 = d.version();
    let m = myedit_core::SearchQuery::plain("aaa").compile().unwrap();
    let plan = d.snapshot().plan_replace_all(&m, "b", None, None).unwrap();
    d.apply_replace_plan(plan).unwrap();
    assert_eq!(map(&d, v0, &[(4, false)]), None);
}

#[test]
fn byte_edits_round_trip_binary_data_with_undo() {
    let dir = TempDir::new("views-bytes");
    let path = dir.join("data.bin");
    let original: Vec<u8> = (0..=255u8).chain([0xEF, 0xBB, 0xBF, 0, 0xFF]).collect();
    fs::write(&path, &original).unwrap();
    let mut d = Document::open_with(
        &path,
        &OpenOptions {
            binary: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(d.is_binary());
    assert_eq!(bytes(&d), original, "binary open keeps every byte");
    // Overwrite a byte in the middle of a UTF-8 lead/continuation pair,
    // insert invalid UTF-8, delete one byte.
    d.replace_bytes(0xC3..0xC4, &[0x00]).unwrap();
    d.replace_bytes(10..10, &[0xFF, 0xFE]).unwrap();
    d.replace_bytes(0..1, &[]).unwrap();
    let mut expect = original.clone();
    expect[0xC3] = 0;
    expect.splice(10..10, [0xFF, 0xFE]);
    expect.remove(0);
    assert_eq!(bytes(&d), expect);
    d.save_blocking().unwrap();
    assert_eq!(fs::read(&path).unwrap(), expect, "saved byte for byte");
    // Each byte edit is one undo step.
    d.undo();
    d.undo();
    d.undo();
    assert_eq!(bytes(&d), original);
    d.redo();
    let mut first = original.clone();
    first[0xC3] = 0;
    assert_eq!(bytes(&d), first);
    assert!(d.replace_bytes(0..10_000, b"x").is_err());
}

#[test]
fn binary_open_keeps_a_utf8_bom() {
    let dir = TempDir::new("views-bom");
    let path = dir.join("bom.bin");
    fs::write(&path, b"\xEF\xBB\xBFabc").unwrap();
    let d = Document::open_with(
        &path,
        &OpenOptions {
            binary: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(bytes(&d), b"\xEF\xBB\xBFabc");
    assert!(!d.has_bom());
}

/// A 2.5 GB sparse file opens as binary at once: the first and last bytes
/// are readable right away, without reading the file.
#[test]
fn huge_sparse_file_opens_binary_fast() {
    let dir = TempDir::new("views-sparse");
    let path = dir.join("sparse.bin");
    let len: u64 = 2_500 << 20;
    {
        let mut f = fs::File::create(&path).unwrap();
        #[cfg(windows)]
        {
            // Mark it sparse so the zeros take no disk space.
            let _ = std::process::Command::new("fsutil")
                .args(["sparse", "setflag"])
                .arg(&path)
                .output();
        }
        f.write_all(b"HEAD").unwrap();
        f.seek(SeekFrom::Start(len - 4)).unwrap();
        f.write_all(b"TAIL").unwrap();
    }
    let t = Instant::now();
    let mut d = Document::open_with(
        &path,
        &OpenOptions {
            binary: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(d.byte_len(), len);
    assert_eq!(&*d.bytes(0..4), b"HEAD");
    assert_eq!(&*d.bytes(len - 4..len), b"TAIL");
    assert_eq!(&*d.bytes(len / 2..len / 2 + 16), &[0u8; 16]);
    let opened = t.elapsed();
    assert!(opened.as_secs_f64() < 2.0, "opened in {opened:?}");
    assert!(matches!(
        d.load_state(),
        LoadState::Ready | LoadState::Indexing { .. }
    ));
    // Editing the tail is a piece-table edit, not a rewrite.
    d.replace_bytes(len - 4..len - 3, b"t").unwrap();
    assert_eq!(&*d.bytes(len - 4..len), b"tAIL");
    drop(d);
    fs::remove_file(&path).unwrap();
}
