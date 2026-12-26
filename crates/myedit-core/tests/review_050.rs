//! Regressions from the 0.5.0 review: change log line deltas around CRLF,
//! versions of replaced documents, edit-delta bases after saves, backups
//! made by the save worker, in-place save crash safety and bounded
//! character boundary lookups.

mod common;

use std::fs;
use std::sync::{Arc, Mutex};

use myedit_core::*;

fn replay(doc: &Document, since: u64, line: u64) -> Option<Option<u64>> {
    let ds = doc.line_changes_since(since)?;
    let mut l = Some(line);
    for d in ds {
        l = l.and_then(|l| d.map_line(l));
    }
    Some(l)
}

fn line_of_text(doc: &Document, needle: &str) -> u64 {
    let n = doc.line_count().known;
    (0..n)
        .find(|&l| doc.line(l).as_deref() == Some(needle))
        .expect("needle")
}

fn content(d: &Document) -> Vec<u8> {
    d.bytes(0..d.byte_len()).into_owned()
}

fn ready(d: &mut Document) {
    for _ in 0..4000 {
        d.poll();
        if matches!(d.load_state(), LoadState::Ready) && !d.is_saving() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    panic!("not ready");
}

/// Polls until the saved file is mapped (or gives up).
fn remapped(d: &mut Document) -> bool {
    for _ in 0..4000 {
        if d.poll().contains(&DocEvent::Remapped) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    false
}

// ---------------------------------------------------------------------
// M2: batch line deltas around CRLF
// ---------------------------------------------------------------------

/// Deleting the "\n" of every CRLF leaves lone "\r" (still line breaks):
/// no line moves.
#[test]
fn batch_delta_crlf_split_lf_removed() {
    let mut d = Document::from_text("a\r\nb\r\nc\r\nd\r\nTARGET\r\n");
    let t0 = line_of_text(&d, "TARGET");
    let v = d.version();
    let ranges: Vec<_> = (0..4u64).map(|i| (i * 3 + 2)..(i * 3 + 3)).collect();
    d.replace_ranges(&ranges, "").unwrap();
    let t1 = line_of_text(&d, "TARGET");
    assert_eq!(
        replay(&d, v, t0),
        Some(Some(t1)),
        "bookmark on TARGET drifts"
    );
}

/// Inserting "\n" right after a lone "\r" joins it into CRLF: no new line.
#[test]
fn batch_delta_cr_joined_into_crlf() {
    let mut d = Document::from_text("a\rb\rc\rTARGET\r");
    let t0 = line_of_text(&d, "TARGET");
    let v = d.version();
    d.apply_edits(&[(2..2, "\n"), (4..4, "\n")]).unwrap();
    let t1 = line_of_text(&d, "TARGET");
    assert_eq!(replay(&d, v, t0), Some(Some(t1)));
}

#[test]
fn batch_delta_crlf_split_via_apply_edits() {
    let mut d = Document::from_text("a\r\nb\r\nc\r\nd\r\nTARGET\r\n");
    let t0 = line_of_text(&d, "TARGET");
    let v = d.version();
    let edits: Vec<(std::ops::Range<u64>, &str)> =
        (0..4u64).map(|i| ((i * 3 + 2)..(i * 3 + 3), "")).collect();
    d.apply_edits(&edits).unwrap();
    let t1 = line_of_text(&d, "TARGET");
    assert_eq!(replay(&d, v, t0), Some(Some(t1)));
}

#[test]
fn single_delta_crlf_split_is_exact() {
    let mut d = Document::from_text("a\r\nb\r\nTARGET\r\n");
    let t0 = line_of_text(&d, "TARGET");
    let v = d.version();
    d.delete(2..3).unwrap();
    let t1 = line_of_text(&d, "TARGET");
    assert_eq!(replay(&d, v, t0), Some(Some(t1)));
    // ... and the "\n" right before the target line.
    let mut d = Document::from_text("a\r\nTARGET\r\n");
    let v = d.version();
    d.delete(2..3).unwrap();
    assert_eq!(replay(&d, v, 1), Some(Some(1)));
}

/// Randomized: a large multi-caret batch (spliced in one pass, its line
/// deltas worked out from the bytes) moves every line exactly like the
/// same edits applied one at a time (each logged from the line index after
/// it), with edits splitting and joining CR LF pairs at both ends of
/// ranges and touching edits.
#[test]
fn batch_line_deltas_match_single_edits() {
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut rnd = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    let pieces = ["\r\n", "\n", "\r", "a", "b", "\r\r\n", "xy"];
    let map = |d: &Document, v: u64, l: u64| replay(d, v, l).expect("known");
    for round in 0..120 {
        let mut text = String::new();
        for i in 0..300 {
            text.push_str(&format!("L{i}"));
            text.push_str(["\r\n", "\n", "\r", ""][rnd(4) as usize]);
        }
        let mut batch = Document::from_text(&text);
        let mut single = Document::from_text(&text);
        let len = batch.byte_len();
        let mut edits: Vec<(std::ops::Range<u64>, String)> = Vec::new();
        let mut pos = 0u64;
        while pos < len {
            let end = (pos + rnd(4)).min(len);
            let mut t = String::new();
            for _ in 0..rnd(3) {
                t.push_str(pieces[rnd(pieces.len() as u64) as usize]);
            }
            // Even rounds: pure inserts / deletes (one logged change each,
            // so applying them one by one is an exact reference).
            if round % 2 == 0 && !t.is_empty() {
                edits.push((pos..pos, t));
            } else if round % 2 == 0 {
                edits.push((pos..end, String::new()));
            } else {
                edits.push((pos..end, t));
            }
            pos = if rnd(4) == 0 { end } else { end + 1 + rnd(12) };
        }
        let edits: Vec<_> = edits
            .into_iter()
            .filter(|(r, t)| !r.is_empty() || !t.is_empty())
            .collect();
        assert!(edits.len() > 70, "batch path");
        let before = Document::from_text(&text);
        let lines = batch.line_count().known;
        let (vb, vs) = (batch.version(), single.version());
        batch.apply_edits(&edits).unwrap();
        for (r, t) in edits.iter().rev() {
            if !r.is_empty() {
                single.delete(r.clone()).unwrap();
            }
            if !t.is_empty() {
                single.insert(r.start, t).unwrap();
            }
        }
        assert_eq!(content(&batch), content(&single));
        // Lines no edit touches (with a byte of margin for terminators
        // joined across the edit) keep their text wherever they go.
        let starts: Vec<u64> = (0..=lines)
            .map(|l| before.offset_of_line(l).unwrap_or(len))
            .collect();
        for l in 0..lines {
            let (s, e) = (starts[l as usize], starts[l as usize + 1]);
            let untouched = !edits.iter().any(|(r, _)| r.start <= e && r.end + 1 >= s);
            let got = map(&batch, vb, l);
            if round % 2 == 0 {
                assert_eq!(got, map(&single, vs, l), "round {round} line {l}");
            }
            if untouched {
                let m = got.unwrap_or_else(|| panic!("round {round}: line {l} lost"));
                assert_eq!(batch.line(m), before.line(l), "round {round} line {l}");
            }
        }
    }
}

// ---------------------------------------------------------------------
// M1: versions of a replaced document
// ---------------------------------------------------------------------

/// A version from another (replaced) document is unknown, never "no
/// change".
#[test]
fn foreign_newer_version_reads_as_unknown() {
    let mut a = Document::from_text("one\ntwo\nthree\nfour\n");
    for _ in 0..20 {
        a.insert(0, "x").unwrap();
    }
    let seen = a.version();
    let b = Document::from_text("only\n");
    assert!(seen > b.version());
    assert_eq!(b.line_changes_since(seen), None);
    assert_eq!(b.edits_since(seen), None);
    assert_eq!(b.changed_since(seen), Some(0));
    let mut offs = [(3u64, false)];
    assert!(!b.map_offsets_since(seen, &mut offs));
}

/// Replacing a tab's document continues the version sequence like a
/// reload: holders of old versions see an unknown change.
#[test]
fn replace_with_continues_versions() {
    let mut a = Document::from_text("one\ntwo\n");
    a.insert(0, "x").unwrap();
    let seen = a.version();
    a.replace_with(Document::from_text("other\n"));
    assert!(a.version() > seen);
    assert_eq!(a.line_changes_since(seen), None);
    assert_eq!(a.changed_since(seen), Some(0));
    assert_eq!(content(&a), b"other\n");
    let v = a.version();
    a.insert(0, "y").unwrap();
    assert_eq!(a.edits_since(v).map(|e| e.len()), Some(1));
}

#[test]
fn replace_bytes_log_round_trip() {
    let mut d = Document::from_text("0123456789");
    let v = d.version();
    d.replace_bytes(2..5, &[0xFF, 0xFE]).unwrap();
    let mut offs = [(8u64, false)];
    assert!(d.map_offsets_since(v, &mut offs));
    assert_eq!(offs[0].0, 7);
    let v2 = d.version();
    d.undo();
    let mut offs = [(7u64, false)];
    assert!(d.map_offsets_since(v2, &mut offs));
    assert_eq!(offs[0].0, 8);
    assert_eq!(d.bytes(0..d.byte_len()).as_ref(), b"0123456789");
}

// ---------------------------------------------------------------------
// H1: edit-delta base after saves
// ---------------------------------------------------------------------

fn moved_line_doc(d: &mut Document) {
    // Move line 5 after line 40 (cut + paste: same length, offsets shift).
    let l5 = d.line_range(5).unwrap();
    let cut = d.text(l5.start..l5.end + 1).into_owned();
    d.delete(l5.start..l5.end + 1).unwrap();
    let at = d.offset_of_line(40).unwrap();
    d.insert(at, &cut).unwrap();
}

fn fifty_lines() -> String {
    (0..50).map(|i| format!("line {i:03}\n")).collect()
}

/// After a save that is not remapped (local copy), the original is still
/// the OLD content: a delta would silently rebuild different text on the
/// saved file, so the document must not offer the file as delta base.
#[test]
fn no_file_delta_after_save_without_remap() {
    let dir = common::TempDir::new("rv-local");
    let p = dir.join("f.txt");
    let text = fifty_lines();
    fs::write(&p, &text).unwrap();
    let opts = OpenOptions {
        force_local_copy: true,
        ..Default::default()
    };
    let mut d = Document::open_with(&p, &opts).unwrap();
    ready(&mut d);
    assert!(d.delta_base_is_file());
    moved_line_doc(&mut d);
    assert_eq!(d.byte_len() as usize, text.len());
    d.save_with(SaveOptions::default()).unwrap();
    ready(&mut d);
    assert!(!d.is_dirty());
    d.insert(0, "Z").unwrap();
    assert!(
        !d.delta_base_is_file(),
        "a file-based delta would be applied to the wrong base"
    );
    // Reloading makes the file the base again.
    d.reload().unwrap();
    ready(&mut d);
    assert!(d.delta_base_is_file());
}

/// A mapped UTF-8 save switches to the saved file: deltas written after
/// that rebuild exactly; an edit made before the switch keeps the old
/// original, which is then not a valid base.
#[test]
fn file_delta_after_remap_is_exact_and_edit_before_remap_is_not_a_base() {
    let dir = common::TempDir::new("rv-remap");
    let p = dir.join("f.txt");
    fs::write(&p, fifty_lines()).unwrap();
    let mut d = Document::open(&p).unwrap();
    ready(&mut d);
    moved_line_doc(&mut d);
    d.save_blocking().unwrap();
    assert!(!d.delta_base_is_file(), "not mapped yet");
    assert!(remapped(&mut d));
    assert!(d.delta_base_is_file());
    d.insert(0, "Z").unwrap();
    let delta = d.snapshot().edit_delta();
    let expected = content(&d);
    let mut back = Document::open(&p).unwrap();
    ready(&mut back);
    back.apply_edit_delta(&delta).unwrap();
    assert!(content(&back) == expected);
    drop(back);

    // Edit right after the save, before the saved file is mapped.
    moved_line_doc(&mut d);
    d.save_blocking().unwrap();
    d.insert(0, "Q").unwrap();
    ready(&mut d);
    for _ in 0..200 {
        d.poll();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!d.delta_base_is_file(), "pending remap dropped: old base");
}

// ---------------------------------------------------------------------
// M5: backup in the save worker
// ---------------------------------------------------------------------

#[test]
fn backup_is_copied_by_the_save_before_replacing() {
    let dir = common::TempDir::new("rv-backup");
    let p = dir.join("f.txt");
    fs::write(&p, "antes\n").unwrap();
    let mut d = Document::open(&p).unwrap();
    ready(&mut d);
    d.insert(0, "nuevo ").unwrap();
    let bak = dir.join("copias").join("f.txt.bak");
    let r = d
        .save_blocking_with(SaveOptions {
            backup: Some(bak.clone()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(r.backup_error, None);
    assert_eq!(fs::read_to_string(&bak).unwrap(), "antes\n");
    assert_eq!(fs::read_to_string(&p).unwrap(), "nuevo antes\n");
    // Also in place, and a failing backup does not stop the save.
    d.insert(0, "2 ").unwrap();
    let r = d
        .save_blocking_with(SaveOptions {
            backup: Some(dir.join("no").join("\0bad")),
            method: SaveMethod::InPlace,
            ..Default::default()
        })
        .unwrap();
    assert!(r.backup_error.is_some());
    assert_eq!(fs::read_to_string(&p).unwrap(), "2 nuevo antes\n");
}

// ---------------------------------------------------------------------
// M7: in-place saves record their staged copy first
// ---------------------------------------------------------------------

#[test]
fn in_place_save_calls_the_staged_hook_first_and_refuses_on_error() {
    let dir = common::TempDir::new("rv-staged");
    let p = dir.join("f.txt");
    fs::write(&p, "viejo\n").unwrap();
    let mut d = Document::open(&p).unwrap();
    ready(&mut d);
    d.insert(0, "nuevo ").unwrap();
    // The hook fails: nothing is overwritten, the edits stay.
    d.set_staged_save_hook(Some(Box::new(|_| Err(std::io::Error::other("sin disco")))));
    let e = d
        .save_blocking_with(SaveOptions {
            method: SaveMethod::InPlace,
            ..Default::default()
        })
        .unwrap_err();
    assert!(e.to_string().contains("sin disco"));
    assert_eq!(fs::read_to_string(&p).unwrap(), "viejo\n");
    assert!(d.is_dirty());
    assert_eq!(content(&d), b"nuevo viejo\n");
    // The hook sees the complete staged content before the copy.
    let seen = Arc::new(Mutex::new(None));
    let s2 = Arc::clone(&seen);
    let target = p.clone();
    d.set_staged_save_hook(Some(Box::new(move |s: &StagedSave| {
        assert_eq!(s.target.file_name(), target.file_name());
        *s2.lock().unwrap() = Some(fs::read(&s.staged)?);
        Ok(())
    })));
    d.save_blocking_with(SaveOptions {
        method: SaveMethod::InPlace,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(seen.lock().unwrap().as_deref(), Some(&b"nuevo viejo\n"[..]));
    assert_eq!(fs::read_to_string(&p).unwrap(), "nuevo viejo\n");
}

/// After a crash mid-copy, the staged file restores the content: the
/// document saves to the target, is modified, and deletes the staged file
/// once dropped.
#[test]
fn open_staged_restores_an_interrupted_in_place_save() {
    let dir = common::TempDir::new("rv-open-staged");
    let target = dir.join("f.txt");
    fs::write(&target, "medio escri").unwrap(); // half-written
    let staged = dir.join(".myedit-1-1.tmp");
    fs::write(&staged, "contenido completo\n").unwrap();
    let mut d = Document::open_staged(&staged, &target, &OpenOptions::default()).unwrap();
    ready(&mut d);
    assert_eq!(content(&d), b"contenido completo\n");
    assert_eq!(d.path(), Some(target.as_path()));
    assert!(d.is_dirty());
    assert!(!d.delta_base_is_file());
    assert!(!d.check_external_change());
    d.save_blocking().unwrap();
    assert_eq!(fs::read_to_string(&target).unwrap(), "contenido completo\n");
    drop(d);
    assert!(!staged.exists(), "staged copy deleted once unused");
}

// ---------------------------------------------------------------------
// M6: bounded character boundary lookups
// ---------------------------------------------------------------------

#[test]
fn char_boundaries_look_at_most_three_bytes() {
    let dir = common::TempDir::new("rv-bound");
    let p = dir.join("b.bin");
    let mut bytes = vec![b'a'];
    bytes.extend(std::iter::repeat_n(0x80u8, 1 << 20));
    fs::write(&p, &bytes).unwrap();
    let mut d = Document::open_with(
        &p,
        &OpenOptions {
            binary: true,
            ..Default::default()
        },
    )
    .unwrap();
    ready(&mut d);
    let mid = 1 << 19;
    let f = d.floor_char_boundary(mid);
    assert!(mid - f <= 3);
    let c = d.ceil_char_boundary(mid);
    assert!(c - mid <= 3);
    assert_eq!(d.ceil_char_boundary(u64::MAX), d.byte_len());
    let t = Document::from_text("añ€b");
    assert_eq!(t.floor_char_boundary(2), 1);
    assert_eq!(t.ceil_char_boundary(2), 3);
    assert_eq!(t.floor_char_boundary(5), 3);
    assert_eq!(t.ceil_char_boundary(4), 6);
}

// ---------------------------------------------------------------------
// L1: binary documents are saved byte for byte
// ---------------------------------------------------------------------

#[test]
fn binary_documents_refuse_encoding_conversion_on_save() {
    let dir = common::TempDir::new("rv-bin-save");
    let p = dir.join("b.bin");
    fs::write(&p, [0u8, 0xFF, 0x80, b'a']).unwrap();
    let opts = OpenOptions {
        binary: true,
        ..Default::default()
    };
    let mut d = Document::open_with(&p, &opts).unwrap();
    ready(&mut d);
    d.insert(0, "x").unwrap();
    for o in [
        SaveOptions {
            encoding: Some(Encoding::Utf16Le),
            ..Default::default()
        },
        SaveOptions {
            bom: Some(true),
            ..Default::default()
        },
    ] {
        assert!(d.save_blocking_with(o).is_err());
        assert_eq!(fs::read(&p).unwrap(), [0u8, 0xFF, 0x80, b'a']);
    }
    d.save_blocking().unwrap();
    assert_eq!(fs::read(&p).unwrap(), [b'x', 0u8, 0xFF, 0x80, b'a']);
}
