//! Saves that would lose data or break the file's identity stop with a
//! [`SaveConflict`] and need an explicit choice: the file changed on disk,
//! hard links, links that must stay links.

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use myedit_core::{DocEvent, Document, SaveConflict, SaveMethod, SaveOptions};

mod common;

fn conflict(r: std::io::Result<myedit_core::SaveReport>) -> SaveConflict {
    let e = r.expect_err("the save must be refused");
    SaveConflict::of(&e)
        .unwrap_or_else(|| panic!("not a conflict: {e}"))
        .clone()
}

fn text(d: &Document) -> String {
    d.text(0..d.byte_len()).into_owned()
}

fn files_in(dir: &Path) -> usize {
    fs::read_dir(dir).unwrap().count()
}

/// Polls until `dir` holds `n` files (the document switched back from a
/// staged copy to the saved file and deleted the copy).
fn settle(d: &mut Document, dir: &Path, n: usize) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while files_in(dir) != n {
        d.poll();
        assert!(
            Instant::now() < deadline,
            "{:?}",
            fs::read_dir(dir)
                .unwrap()
                .flatten()
                .map(|e| e.file_name())
                .collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Another program replaced the file after we opened it: saving over it
/// discards that version, so it needs `overwrite_changed`.
#[test]
fn external_change_needs_confirmation() {
    let dir = common::TempDir::new("ext-confirm");
    let p = dir.join("a.txt");
    fs::write(&p, "one\n").unwrap();
    let mut d = Document::open(&p).unwrap();
    d.insert(0, "mine ").unwrap();
    let new = dir.join("a.new");
    fs::write(&new, "theirs, longer\n").unwrap();
    fs::rename(&new, &p).unwrap();
    assert_eq!(conflict(d.save_blocking()), SaveConflict::ExternalChange);
    assert_eq!(fs::read_to_string(&p).unwrap(), "theirs, longer\n");
    assert!(d.is_dirty() && d.can_undo());
    assert_eq!(files_in(&dir), 1, "no temp file left");
    let msg = d.save_blocking().unwrap_err().to_string();
    assert!(msg.contains("cambió en disco"), "{msg}");
    // Confirmed.
    d.save_blocking_with(SaveOptions {
        overwrite_changed: true,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(fs::read_to_string(&p).unwrap(), "mine one\n");
    assert!(!d.check_external_change());
    // A save as to another file is not about the change of this one.
    d.insert(0, "x").unwrap();
    d.save_blocking().unwrap();
}

/// Same size, same modification time, but another file (replaced by a
/// rename): still an external change.
#[test]
fn same_size_same_mtime_replacement_is_detected() {
    let dir = common::TempDir::new("ext-inode");
    let p = dir.join("a.txt");
    fs::write(&p, "AAAA\n").unwrap();
    let mtime = fs::metadata(&p).unwrap().modified().unwrap();
    let d = Document::open(&p).unwrap();
    assert!(!d.check_external_change());
    let new = dir.join("b.txt");
    fs::write(&new, "BBBB\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&new)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    fs::rename(&new, &p).unwrap();
    let m = fs::metadata(&p).unwrap();
    assert_eq!((m.len(), m.modified().unwrap()), (5, mtime));
    assert!(d.check_external_change());
}

#[test]
fn hard_links_ask_and_both_choices_work() {
    let dir = common::TempDir::new("hardlinks");
    let a = dir.join("a.txt");
    let b = dir.join("b.txt");
    fs::write(&a, "hello\n").unwrap();
    fs::hard_link(&a, &b).unwrap();

    // Default: ask.
    let mut d = Document::open(&a).unwrap();
    d.insert(0, "1 ").unwrap();
    assert_eq!(conflict(d.save_blocking()), SaveConflict::HardLinks(2));
    assert_eq!(fs::read_to_string(&a).unwrap(), "hello\n");
    assert_eq!(files_in(&dir), 2, "no temp file left");

    // In place: both names see the new content and stay one file.
    d.save_blocking_with(SaveOptions {
        method: SaveMethod::InPlace,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(fs::read_to_string(&a).unwrap(), "1 hello\n");
    assert_eq!(fs::read_to_string(&b).unwrap(), "1 hello\n");
    assert!(!d.is_dirty());
    assert!(!d.check_external_change());
    settle(&mut d, &dir, 2); // staged copy removed
                             // The document keeps working on the new content.
    d.insert(0, "2 ").unwrap();
    assert_eq!(text(&d), "2 1 hello\n");
    d.save_blocking_with(SaveOptions {
        method: SaveMethod::InPlace,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(fs::read_to_string(&b).unwrap(), "2 1 hello\n");
    // Shorter content is trimmed.
    let len = d.byte_len();
    d.delete(0..len - 3).unwrap();
    d.save_blocking_with(SaveOptions {
        method: SaveMethod::InPlace,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(fs::read_to_string(&b).unwrap(), "lo\n");

    // Replace: the other name keeps the old content.
    d.insert(0, "new ").unwrap();
    d.save_blocking_with(SaveOptions {
        method: SaveMethod::Replace,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(fs::read_to_string(&a).unwrap(), "new lo\n");
    assert_eq!(fs::read_to_string(&b).unwrap(), "lo\n");
    // No longer linked: saves go through without asking.
    d.insert(0, "x").unwrap();
    d.save_blocking().unwrap();
    // Staged copies still referenced by the undo history go with it.
    drop(d);
    assert_eq!(files_in(&dir), 2);
}

/// A background save reports the conflict as an event, with what to retry.
#[test]
fn background_conflict_event_and_retry() {
    let dir = common::TempDir::new("bg-conflict");
    let a = dir.join("a.txt");
    fs::write(&a, "x\n".repeat(1000)).unwrap();
    fs::hard_link(&a, dir.join("b.txt")).unwrap();
    let mut d = Document::open(&a).unwrap();
    d.insert(0, "y").unwrap();
    // Detected before anything runs in the background.
    let e = d.save().unwrap_err();
    assert_eq!(SaveConflict::of(&e), Some(&SaveConflict::HardLinks(2)));
    assert!(!d.is_saving());
    d.save_with(SaveOptions {
        method: SaveMethod::InPlace,
        ..Default::default()
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let saved = loop {
        let ev = d.poll();
        if let Some(e) = ev
            .into_iter()
            .find(|e| matches!(e, DocEvent::Saved(_) | DocEvent::SaveFailed(_)))
        {
            break e;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(matches!(saved, DocEvent::Saved(_)), "{saved:?}");
    assert!(!d.is_saving());
    assert_eq!(
        fs::read_to_string(dir.join("b.txt")).unwrap(),
        format!("y{}", "x\n".repeat(1000))
    );
}

#[cfg(any(unix, windows))]
fn symlink(to: &Path, at: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(to, at);
    #[cfg(windows)]
    return std::os::windows::fs::symlink_file(to, at);
}

/// Saving through a symbolic link writes the file it points to; the link
/// stays a link (also for relative links and chains of links).
#[test]
fn saving_through_symlinks_keeps_the_link() {
    let dir = common::TempDir::new("symlink-save");
    fs::create_dir(dir.join("real")).unwrap();
    let real = dir.join("real").join("f.txt");
    fs::write(&real, "hello\n").unwrap();
    let link = dir.join("link.txt");
    if symlink(&real, &link).is_err() {
        eprintln!("cannot create symbolic links here (Windows without developer mode): skipped");
        return;
    }
    let rel = dir.join("rel.txt");
    symlink(Path::new("real/f.txt"), &rel).unwrap();
    let chain = dir.join("chain.txt");
    symlink(&rel, &chain).unwrap();
    for (n, l) in [&link, &rel, &chain].into_iter().enumerate() {
        let mut d = Document::open(l).unwrap();
        d.insert(0, &format!("{n}")).unwrap();
        let rep = d.save_blocking().unwrap();
        assert_eq!(rep.path, *l, "the user's path is kept");
        assert_eq!(d.path(), Some(l.as_path()));
        assert!(fs::symlink_metadata(l).unwrap().file_type().is_symlink());
        assert!(!d.check_external_change());
    }
    assert_eq!(fs::read_to_string(&real).unwrap(), "210hello\n");
    assert_eq!(
        fs::read_dir(dir.join("real")).unwrap().count(),
        1,
        "no temp file left next to the target"
    );
    // A link to a missing file: a clear error, nothing created.
    let dangling = dir.join("dangling.txt");
    symlink(&dir.join("real").join("gone.txt"), &dangling).unwrap();
    let mut d = Document::from_text("abc");
    let e = d
        .save_as_blocking(&dangling, SaveOptions::default())
        .unwrap_err();
    assert!(e.to_string().contains("no existe"), "{e}");
    assert!(!dir.join("real").join("gone.txt").exists());
}
