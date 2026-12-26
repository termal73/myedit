//! File-level tests: open/save round-trips, encodings, background jobs.

use std::fs;
use std::time::{Duration, Instant};

use myedit_core::{
    DocEvent, Document, Encoding, LineEnding, LoadState, OpenOptions, SaveOptions, SearchQuery,
};

mod common;

fn temp_dir(name: &str) -> common::TempDir {
    common::TempDir::new(name)
}

fn poll_until(
    doc: &mut Document,
    mut pred: impl FnMut(&[DocEvent], &Document) -> bool,
) -> Vec<DocEvent> {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut all = Vec::new();
    loop {
        let ev = doc.poll();
        all.extend(ev.iter().cloned());
        if pred(&all, doc) {
            return all;
        }
        assert!(
            Instant::now() < deadline,
            "timed out; events so far: {all:?}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn text(doc: &Document) -> String {
    doc.text(0..doc.byte_len()).into_owned()
}

#[test]
fn utf8_bom_crlf_save_roundtrip_keeps_undo() {
    let dir = temp_dir("utf8");
    let p = dir.join("a.txt");
    fs::write(&p, b"\xEF\xBB\xBFline one\r\nline two\r\nl\xC3\xADnea tres").unwrap();
    let mut doc = Document::open(&p).unwrap();
    assert_eq!(
        (doc.encoding(), doc.has_bom(), doc.line_ending()),
        (Encoding::Utf8, true, LineEnding::CrLf)
    );
    assert_eq!(doc.line(2).as_deref(), Some("línea tres"));
    let at = doc.offset_of_line(1).unwrap();
    doc.insert(at, &format!("inserted{}", doc.newline()))
        .unwrap();
    assert!(doc.is_dirty());
    let rep = doc.save_blocking().unwrap();
    assert!(!doc.is_dirty());
    assert_eq!(rep.bytes_written, fs::metadata(&p).unwrap().len());
    assert_eq!(
        fs::read(&p).unwrap(),
        b"\xEF\xBB\xBFline one\r\ninserted\r\nline two\r\nl\xC3\xADnea tres"
    );
    // The document switches to mapping the new file once it is indexed.
    poll_until(&mut doc, |ev, _| ev.contains(&DocEvent::Remapped));
    assert_eq!(doc.piece_count(), 1);
    assert_eq!(doc.line(1).as_deref(), Some("inserted"));
    // Undo still works across the save (old buffers stay referenced).
    doc.undo();
    assert_eq!(text(&doc), "line one\r\nline two\r\nlínea tres");
    assert!(doc.is_dirty());
    doc.save_blocking().unwrap();
    assert_eq!(
        fs::read(&p).unwrap(),
        b"\xEF\xBB\xBFline one\r\nline two\r\nl\xC3\xADnea tres"
    );
    // No temp files left behind.
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
}

#[test]
fn background_save_with_progress_and_concurrent_edit() {
    let dir = temp_dir("bgsave");
    let p = dir.join("b.txt");
    let body = "0123456789abcdef\n".repeat(200_000);
    fs::write(&p, &body).unwrap();
    let mut doc = Document::open(&p).unwrap();
    doc.insert(0, "HEAD\n").unwrap();
    doc.save().unwrap();
    assert!(doc.is_saving());
    // Edit while the save runs: the saved file must not contain it.
    doc.insert(0, "x").unwrap();
    let ev = poll_until(&mut doc, |ev, _| {
        ev.iter()
            .any(|e| matches!(e, DocEvent::Saved(_) | DocEvent::SaveFailed(_)))
    });
    assert!(ev.iter().any(|e| matches!(e, DocEvent::Saved(_))), "{ev:?}");
    assert!(doc.is_dirty());
    let on_disk = fs::read_to_string(&p).unwrap();
    assert_eq!(on_disk.len(), body.len() + 5);
    assert!(on_disk.starts_with("HEAD\n0123"));
    assert!(text(&doc).starts_with("xHEAD\n"));
    // No remap because the document changed after the snapshot.
    std::thread::sleep(Duration::from_millis(50));
    assert!(!doc.poll().contains(&DocEvent::Remapped));
}

#[test]
fn utf16_and_1252_roundtrip() {
    let dir = temp_dir("enc");
    let content = "héllo\r\nwörld €\r\n日本";
    for (enc, bom) in [
        (Encoding::Utf16Le, true),
        (Encoding::Utf16Be, true),
        (Encoding::Utf16Le, false),
    ] {
        let mut bytes = if bom { enc.bom().to_vec() } else { Vec::new() };
        for u in content.encode_utf16() {
            bytes.extend_from_slice(&if enc == Encoding::Utf16Le {
                u.to_le_bytes()
            } else {
                u.to_be_bytes()
            });
        }
        let p = dir.join(format!("{enc:?}{bom}.txt"));
        fs::write(&p, &bytes).unwrap();
        let mut doc = Document::open(&p).unwrap();
        assert_eq!((doc.encoding(), doc.has_bom()), (enc, bom));
        assert_eq!(text(&doc), content);
        assert_eq!(doc.line(1).as_deref(), Some("wörld €"));
        doc.save_blocking().unwrap();
        assert_eq!(fs::read(&p).unwrap(), bytes, "{enc:?}");
    }
    let p = dir.join("cp1252.txt");
    let bytes = b"caf\xe9 \x80 \x93quoted\x94\r\n".to_vec();
    fs::write(&p, &bytes).unwrap();
    let mut doc = Document::open(&p).unwrap();
    assert_eq!(doc.encoding(), Encoding::Windows1252);
    assert_eq!(
        doc.line(0).as_deref(),
        Some("café € \u{201c}quoted\u{201d}")
    );
    doc.save_blocking().unwrap();
    assert_eq!(fs::read(&p).unwrap(), bytes);
    doc.insert(0, "日").unwrap();
    let rep = doc.save_blocking().unwrap();
    assert_eq!(rep.unmappable_chars, 1);
    // Save-as converts to another encoding.
    let q = dir.join("as-utf8.txt");
    let rep = doc
        .save_as_blocking(
            &q,
            SaveOptions {
                encoding: Some(Encoding::Utf8),
                bom: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(rep.encoding, Encoding::Utf8);
    assert_eq!(
        fs::read_to_string(&q).unwrap(),
        "日café € \u{201c}quoted\u{201d}\r\n"
    );
    assert_eq!(doc.path(), Some(q.as_path()));
}

#[test]
fn large_utf16_transcodes_in_background() {
    let dir = temp_dir("bigutf16");
    let p = dir.join("big16.txt");
    let line = "Ünïcödé line with some text €\r\n";
    let n = 320_000; // ~20 MB in UTF-16, above the inline limit
    let mut bytes = Encoding::Utf16Le.bom().to_vec();
    for _ in 0..n {
        for u in line.encode_utf16() {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
    }
    assert!(bytes.len() as u64 > myedit_core::INLINE_TRANSCODE_LIMIT);
    fs::write(&p, &bytes).unwrap();
    let mut doc = Document::open(&p).unwrap();
    assert!(matches!(doc.load_state(), LoadState::Transcoding { .. }));
    assert_eq!(doc.insert(0, "x"), Err(myedit_core::EditError::NotReady));
    poll_until(&mut doc, |_, d| d.load_state() == LoadState::Ready);
    assert_eq!(doc.line_count().known, n + 1);
    assert_eq!(doc.line(n - 1).as_deref(), Some(line.trim_end()));
    let m = SearchQuery::plain("€\r\nÜ").compile().unwrap();
    assert_eq!(
        doc.find_next(&m, 0).map(|r| r.start),
        Some(line.len() as u64 - 5)
    );
    doc.save_blocking().unwrap();
    assert!(fs::read(&p).unwrap() == bytes);
}

#[test]
fn external_change_and_reload() {
    let dir = temp_dir("ext");
    let p = dir.join("e.txt");
    fs::write(&p, "one\n").unwrap();
    let mut doc = Document::open(&p).unwrap();
    assert!(!doc.check_external_change());
    // Another program replaces the file atomically (allowed: we share delete).
    let tmp = dir.join("e.new");
    fs::write(&tmp, "two\nlines\n").unwrap();
    fs::rename(&tmp, &p).unwrap();
    assert!(doc.check_external_change());
    assert_eq!(text(&doc), "one\n"); // our mapping still shows the old bytes
    doc.reload().unwrap();
    assert_eq!(text(&doc), "two\nlines\n");
    assert!(!doc.check_external_change());
}

#[cfg(windows)]
#[test]
fn save_preserves_attributes_and_creation_time() {
    use std::os::windows::fs::MetadataExt;
    let dir = temp_dir("attrs");
    let p = dir.join("h.txt");
    fs::write(&p, "hidden file\n").unwrap();
    let st = std::process::Command::new("attrib")
        .arg("+h")
        .arg(&p)
        .status()
        .unwrap();
    assert!(st.success());
    let created = fs::metadata(&p).unwrap().created().unwrap();
    std::thread::sleep(Duration::from_millis(30));
    let mut doc = Document::open(&p).unwrap();
    doc.insert(0, "edited ").unwrap();
    doc.save_blocking().unwrap();
    let m = fs::metadata(&p).unwrap();
    assert_ne!(m.file_attributes() & 0x2, 0, "hidden attribute kept");
    assert_eq!(m.created().unwrap(), created);
    assert_eq!(fs::read_to_string(&p).unwrap(), "edited hidden file\n");
}

#[cfg(windows)]
#[test]
fn file_held_open_for_writing_by_another_process() {
    let dir = temp_dir("shared");
    let p = dir.join("log.txt");
    fs::write(&p, "a\nb\n").unwrap();
    // std opens with read|write|delete sharing, like a typical log writer.
    let writer = fs::OpenOptions::new().append(true).open(&p).unwrap();
    let doc = Document::open(&p).unwrap();
    assert!(doc.shared_write());
    assert_eq!(doc.line(1).as_deref(), Some("b"));
    drop(writer);
    // Without a writer we deny write sharing.
    let doc2 = Document::open(&p).unwrap();
    assert!(!doc2.shared_write());
    assert!(fs::OpenOptions::new().append(true).open(&p).is_err());
}

#[test]
#[allow(clippy::permissions_set_readonly_false)] // restores our own temp file
fn save_to_read_only_file_keeps_history_and_dirty_state() {
    let dir = temp_dir("readonly");
    let p = dir.join("ro.txt");
    fs::write(&p, "original\n").unwrap();
    let mut doc = Document::open(&p).unwrap();
    doc.insert(0, "edit ").unwrap();
    let mut perm = fs::metadata(&p).unwrap().permissions();
    perm.set_readonly(true);
    fs::set_permissions(&p, perm.clone()).unwrap();
    let err = doc.save_blocking().unwrap_err();
    perm.set_readonly(false);
    fs::set_permissions(&p, perm).unwrap();
    assert!(err.to_string().contains("solo lectura"), "{err}");
    assert_eq!(fs::read_to_string(&p).unwrap(), "original\n");
    assert_eq!(text(&doc), "edit original\n");
    assert!(doc.is_dirty());
    assert!(doc.can_undo());
    doc.undo();
    assert_eq!(text(&doc), "original\n");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "temp file removed");
}

#[cfg(windows)]
#[test]
fn save_while_another_program_holds_the_file_without_delete_sharing() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = temp_dir("excel");
    let p = dir.join("book.csv");
    fs::write(&p, "a;b\n").unwrap();
    // Like Excel: read/write access, sharing read|write but not delete.
    let other = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0x1 | 0x2)
        .open(&p)
        .unwrap();
    let mut doc = Document::open(&p).unwrap();
    doc.insert(0, "x;y\n").unwrap();
    let err = doc.save_blocking().unwrap_err();
    assert!(
        err.to_string()
            .contains("Otro programa tiene el archivo abierto"),
        "{err}"
    );
    assert_eq!(text(&doc), "x;y\na;b\n");
    assert!(doc.is_dirty());
    assert!(doc.can_undo());
    assert_eq!(fs::read_to_string(&p).unwrap(), "a;b\n");
    drop(other);
    doc.save_blocking().unwrap();
    assert_eq!(fs::read_to_string(&p).unwrap(), "x;y\na;b\n");
    assert!(!doc.is_dirty());
    assert!(doc.can_undo(), "history survives the successful save too");
}

#[test]
fn reload_is_refused_while_saving() {
    let dir = temp_dir("reloadsave");
    let p = dir.join("r.txt");
    fs::write(&p, "0123456789\n".repeat(300_000)).unwrap();
    let mut doc = Document::open(&p).unwrap();
    doc.insert(0, "x").unwrap();
    doc.save().unwrap();
    if doc.is_saving() {
        assert!(doc.reload().is_err());
        assert!(text(&doc).starts_with("x0123"));
    }
    poll_until(&mut doc, |ev, _| {
        ev.iter().any(|e| matches!(e, DocEvent::Saved(_)))
    });
    doc.reload().unwrap();
    assert!(text(&doc).starts_with("x0123"));
}

#[test]
fn forced_local_copy_small_and_large() {
    let dir = temp_dir("localcopy");
    let opts = OpenOptions {
        force_local_copy: true,
        ..OpenOptions::default()
    };
    // Small: read into memory.
    let p = dir.join("small.txt");
    fs::write(&p, "uno\ndos\n").unwrap();
    let mut doc = Document::open_with(&p, &opts).unwrap();
    assert!(doc.is_local_copy());
    assert_eq!(doc.line(1).as_deref(), Some("dos"));
    // The original is not held: another program may replace it in place.
    fs::OpenOptions::new().write(true).open(&p).unwrap();
    doc.insert(0, "cero\n").unwrap();
    doc.save_blocking().unwrap();
    assert_eq!(fs::read_to_string(&p).unwrap(), "cero\nuno\ndos\n");
    assert!(doc.is_local_copy());
    std::thread::sleep(Duration::from_millis(50));
    assert!(
        !doc.poll().contains(&DocEvent::Remapped),
        "never maps the real file"
    );
    // Large: copied to a local temp file in the background with progress.
    let p = dir.join("big.txt");
    let line = "línea de prueba 0123456789\n";
    let n = (myedit_core::LOCAL_MEMORY_LIMIT as usize / line.len()) + 1000;
    fs::write(&p, line.repeat(n)).unwrap();
    let mut doc = Document::open_with(&p, &opts).unwrap();
    assert!(doc.is_local_copy());
    assert!(
        matches!(
            doc.load_state(),
            LoadState::Copying { .. } | LoadState::Indexing { .. } | LoadState::Ready
        ),
        "{:?}",
        doc.load_state()
    );
    poll_until(&mut doc, |_, d| d.load_state() == LoadState::Ready);
    assert_eq!(doc.line_count().known, n as u64 + 1);
    assert_eq!(doc.line(n as u64 - 1).as_deref(), Some(line.trim_end()));
    // The original can be modified by others (it is not mapped).
    fs::OpenOptions::new().write(true).open(&p).unwrap();
    doc.insert(0, "X").unwrap();
    doc.save_blocking().unwrap();
    assert_eq!(fs::metadata(&p).unwrap().len(), (line.len() * n + 1) as u64);
    // Reload keeps using a local copy.
    doc.reload().unwrap();
    assert!(doc.is_local_copy());
}

#[test]
fn save_then_replace_all_survives_the_post_save_remap() {
    let dir = temp_dir("saverepl");
    let p = dir.join("r.txt");
    fs::write(&p, "uno dos uno\n".repeat(50_000)).unwrap();
    let mut doc = Document::open(&p).unwrap();
    doc.insert(0, "uno\n").unwrap();
    doc.save_blocking().unwrap();
    // "Reemplazar todo" starts right after the save, before the remap.
    let snap = doc.snapshot_for_replace();
    let m = SearchQuery::plain("uno").compile().unwrap();
    let worker = std::thread::spawn(move || snap.plan_replace_all(&m, "1", None, None).unwrap());
    // The remap's index finishes meanwhile; poll must not switch buffers.
    std::thread::sleep(Duration::from_millis(300));
    for _ in 0..50 {
        assert!(
            !doc.poll().contains(&DocEvent::Remapped),
            "remap deferred while a plan is pending"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let plan = worker.join().unwrap();
    for _ in 0..10 {
        assert!(
            !doc.poll().contains(&DocEvent::Remapped),
            "the finished plan still holds the remap"
        );
    }
    assert_eq!(doc.apply_replace_plan(plan).unwrap(), 100_001);
    assert_eq!(text(&doc), format!("1\n{}", "1 dos 1\n".repeat(50_000)));
    doc.undo();
    assert_eq!(
        text(&doc),
        format!("uno\n{}", "uno dos uno\n".repeat(50_000))
    );
    assert!(!doc.is_dirty());
    // A dropped (cancelled) plan releases the hold: the next remap goes ahead.
    doc.insert(0, "x").unwrap();
    doc.save_blocking().unwrap();
    let snap = doc.snapshot_for_replace();
    std::thread::sleep(Duration::from_millis(300));
    assert!(!doc.poll().contains(&DocEvent::Remapped));
    drop(snap);
    poll_until(&mut doc, |ev, _| ev.contains(&DocEvent::Remapped));
    assert_eq!(doc.piece_count(), 1);
    assert_eq!(
        text(&doc),
        format!("xuno\n{}", "uno dos uno\n".repeat(50_000))
    );
}
