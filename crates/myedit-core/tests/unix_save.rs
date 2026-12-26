//! Linux regression tests for data safety: saving after the file was
//! truncated under the mapping, lease probes racing with writers, SIGBUS
//! sent by other processes, symbolic links across filesystems, extended
//! attributes and special modes on save, folders without write permission.

#![cfg(target_os = "linux")]

use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use myedit_core::{
    DocEvent, Document, OpenOptions, ReadMode, SaveConflict, SaveMethod, SaveOptions,
};

mod common;

fn conflict(r: std::io::Result<myedit_core::SaveReport>) -> SaveConflict {
    let e = r.expect_err("the save must be refused");
    SaveConflict::of(&e)
        .unwrap_or_else(|| panic!("not a conflict: {e}"))
        .clone()
}

/// Runs this binary's test `name` in a child process with `env` set and
/// returns its exit status (the child takes the `env` branch of the test).
fn run_child(name: &str, env: &[(&str, &std::ffi::OsStr)]) -> std::process::ExitStatus {
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args(["--exact", name, "--nocapture", "--test-threads=1"]);
    for (k, v) in env {
        c.env(k, v);
    }
    c.status().unwrap()
}

fn log_lines(n: usize) -> Vec<u8> {
    let mut data = Vec::new();
    for i in 0..n {
        data.extend_from_slice(format!("line {i:06} of the log\n").as_bytes());
    }
    data
}

fn wait_indexed(d: &mut Document) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !d.line_count().complete {
        d.poll();
        assert!(Instant::now() < deadline, "indexing timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn set_xattr(p: &Path, name: &str, value: &[u8]) -> bool {
    let (cp, cn) = (
        CString::new(p.as_os_str().as_bytes()).unwrap(),
        CString::new(name).unwrap(),
    );
    // SAFETY: NUL-terminated strings and a valid value buffer.
    unsafe {
        libc::setxattr(
            cp.as_ptr(),
            cn.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
        ) == 0
    }
}

fn get_xattr(p: &Path, name: &str) -> Option<Vec<u8>> {
    let (cp, cn) = (
        CString::new(p.as_os_str().as_bytes()).unwrap(),
        CString::new(name).unwrap(),
    );
    let mut buf = vec![0u8; 256];
    // SAFETY: as above, with a writable buffer of that length.
    let n = unsafe { libc::getxattr(cp.as_ptr(), cn.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    (n >= 0).then(|| {
        buf.truncate(n as usize);
        buf
    })
}

/// logrotate `copytruncate`: the file we map is emptied and a new line is
/// written. Saving must not write the vanished part as NULs over it: it is
/// refused and the file keeps the new content; "Guardar como" also asks and
/// writes what is in memory only once confirmed. Mapped and unbuffered
/// reads report the damage alike.
#[test]
fn saving_after_copytruncate_is_refused() {
    for mode in [ReadMode::Cached, ReadMode::Uncached] {
        let dir = common::TempDir::new(&format!("copytruncate-{mode:?}"));
        let p = dir.join("app.log");
        fs::write(&p, log_lines(50_000)).unwrap();
        let opts = OpenOptions {
            read_mode: mode,
            ..Default::default()
        };
        let mut d = Document::open_with(&p, &opts).unwrap();
        wait_indexed(&mut d);
        assert_eq!(d.direct_reads(), mode == ReadMode::Uncached);
        assert!(!d.source_damaged());
        d.insert(0, "edit ").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&p)
            .unwrap()
            .set_len(0)
            .unwrap();
        fs::write(&p, b"NEW LOG LINE AFTER ROTATION\n").unwrap();
        assert!(d.check_external_change());
        assert!(d.source_damaged(), "{mode:?}");
        assert_eq!(conflict(d.save_blocking()), SaveConflict::SourceDamaged);
        let msg = d.save_blocking().unwrap_err().to_string();
        assert!(
            msg.contains("se truncó") && msg.contains("Guardar como"),
            "{msg}"
        );
        // Confirming the external change alone is not enough.
        let r = d.save_blocking_with(SaveOptions {
            overwrite_changed: true,
            ..Default::default()
        });
        assert_eq!(conflict(r), SaveConflict::SourceDamaged);
        assert_eq!(
            fs::read(&p).unwrap(),
            b"NEW LOG LINE AFTER ROTATION\n",
            "untouched, no NULs"
        );
        assert!(d.is_dirty() && d.can_undo());
        // "Guardar como" asks too ...
        let q = dir.join("copy.log");
        let r = d.save_as_blocking(&q, SaveOptions::default());
        assert_eq!(conflict(r), SaveConflict::SourceDamaged);
        assert!(!q.exists());
        assert_eq!(fs::read_dir(&*dir).unwrap().count(), 1, "no temp file");
        // ... and writes what is in memory once confirmed.
        d.save_as_blocking(
            &q,
            SaveOptions {
                allow_damaged: true,
                ..Default::default()
            },
        )
        .unwrap();
        let saved = fs::read(&q).unwrap();
        assert_eq!(saved.len() as u64, d.byte_len());
        // The rewritten first bytes show through the shared mapping.
        assert!(
            saved.starts_with(b"edit NEW LOG LINE"),
            "{:?}",
            &saved[..40]
        );
        assert_eq!(fs::read(&p).unwrap(), b"NEW LOG LINE AFTER ROTATION\n");
        // Reopening the rotated log: saves work again.
        let mut d = Document::open_with(&p, &opts).unwrap();
        assert!(!d.source_damaged());
        d.insert(0, "x").unwrap();
        d.save_blocking().unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"xNEW LOG LINE AFTER ROTATION\n");
    }
}

/// The file shrinks while a background save reads it: the save stops
/// before replacing anything (or finished before: then no NULs).
#[test]
fn truncation_during_a_save_is_caught_before_replacing() {
    let dir = common::TempDir::new("trunc-during-save");
    let p = dir.join("big.log");
    fs::write(&p, log_lines(2_000_000)).unwrap();
    let mut d = Document::open(&p).unwrap();
    wait_indexed(&mut d);
    d.insert(0, "edit ").unwrap();
    d.save().unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&p)
        .unwrap()
        .set_len(10)
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let ev = loop {
        let found = d.poll().into_iter().find(|e| {
            matches!(
                e,
                DocEvent::Saved(_) | DocEvent::SaveFailed(_) | DocEvent::SaveConflict { .. }
            )
        });
        if let Some(e) = found {
            break e;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    };
    match ev {
        DocEvent::SaveConflict { conflict, .. } => {
            assert_eq!(conflict, SaveConflict::SourceDamaged);
            assert_eq!(fs::metadata(&p).unwrap().len(), 10, "not replaced");
        }
        DocEvent::Saved(_) => assert!(!fs::read(&p).unwrap().contains(&0), "no NULs"),
        e => panic!("{e:?}"),
    }
    assert_eq!(fs::read_dir(&*dir).unwrap().count(), 1, "no temp file left");
}

/// Truncations and regrowth racing with reads for a while: never a crash.
#[test]
fn truncate_and_regrow_while_reading() {
    let dir = common::TempDir::new("torture");
    let p = dir.join("t.txt");
    let data = log_lines(300_000);
    let len = data.len() as u64;
    fs::write(&p, &data).unwrap();
    let mut d = Document::open(&p).unwrap();
    wait_indexed(&mut d);
    let stop = Arc::new(AtomicBool::new(false));
    let t = {
        let (stop, p) = (Arc::clone(&stop), p.clone());
        std::thread::spawn(move || {
            let mut k = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let f = fs::OpenOptions::new().write(true).open(&p).unwrap();
                f.set_len((k * 7919) % len).unwrap();
                f.set_len(len).unwrap();
                k += 1;
            }
            k
        })
    };
    let start = Instant::now();
    let mut i = 0u64;
    while start.elapsed() < Duration::from_secs(3) {
        let _ = d.line((i * 104_729) % 300_000);
        let a = (i * 65_537) % len;
        let _ = d.bytes(a..(a + 100).min(len));
        i += 1;
    }
    stop.store(true, Ordering::Relaxed);
    assert!(t.join().unwrap() > 0);
    assert!(d.source_damaged() || i > 0);
}

/// Another process opening the file for writing while `Document::open`
/// holds its probe lease used to deliver SIGIO, whose default action
/// killed the editor.
#[test]
fn lease_break_during_open_does_not_kill() {
    if let Some(p) = std::env::var_os("MYEDIT_LEASE_FILE") {
        let start = Instant::now();
        let mut n = 0;
        while start.elapsed() < Duration::from_secs(5) {
            let _ = Document::open(&p).unwrap().shared_write();
            n += 1;
        }
        eprintln!("{n} opens survived");
        return;
    }
    let dir = common::TempDir::new("lease");
    let p = dir.join("hot.log");
    fs::write(&p, "x\n").unwrap();
    let mut writer = Command::new("sh")
        .arg("-c")
        .arg(format!("while :; do : >> '{}'; done", p.display()))
        .spawn()
        .unwrap();
    let st = run_child(
        "lease_break_during_open_does_not_kill",
        &[("MYEDIT_LEASE_FILE", p.as_os_str())],
    );
    let _ = writer.kill();
    let _ = writer.wait();
    assert!(st.success(), "child: {st:?}");
}

/// `kill -BUS` from another process must neither kill the editor nor turn
/// the truncation protection off.
#[test]
fn sigbus_sent_by_another_process_is_ignored() {
    if std::env::var_os("MYEDIT_KILL_CHILD").is_some() {
        let dir = common::TempDir::new("killbus");
        let p = dir.join("a.txt");
        fs::write(&p, vec![b'a'; 8 << 20]).unwrap();
        let d = Document::open(&p).unwrap();
        // SAFETY: signals ourselves.
        unsafe { libc::kill(libc::getpid(), libc::SIGBUS) };
        std::thread::sleep(Duration::from_millis(50));
        fs::OpenOptions::new()
            .write(true)
            .open(&p)
            .unwrap()
            .set_len(10)
            .unwrap();
        let b = d.bytes(6_000_000..6_000_010);
        assert_eq!(&b[..], &[0u8; 10]);
        assert!(d.source_damaged());
        return;
    }
    let st = run_child(
        "sigbus_sent_by_another_process_is_ignored",
        &[("MYEDIT_KILL_CHILD", std::ffi::OsStr::new("1"))],
    );
    assert!(st.success(), "child: {st:?}");
}

/// A link to a file on another filesystem (/dev/shm, tmpfs): the target is
/// written (temp file next to it, so the rename works), the link stays.
#[test]
fn symlink_to_another_filesystem_is_written_through() {
    let dir = common::TempDir::new("symlink-x");
    let shm = Path::new("/dev/shm");
    if !shm.is_dir() {
        eprintln!("no /dev/shm: skipped");
        return;
    }
    let real = shm.join(format!("myedit-symx-{}", std::process::id()));
    fs::write(&real, "hello\n").unwrap();
    fs::set_permissions(&real, fs::Permissions::from_mode(0o640)).unwrap();
    let link = dir.join("link.txt");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let mut d = Document::open(&link).unwrap();
    d.insert(0, "Y").unwrap();
    d.save_blocking().unwrap();
    assert!(fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read_to_string(&real).unwrap(), "Yhello\n");
    assert_eq!(fs::metadata(&real).unwrap().mode() & 0o7777, 0o640);
    assert!(!d.check_external_change());
    d.insert(0, "Z").unwrap();
    d.save_blocking().unwrap();
    assert_eq!(fs::read_to_string(&real).unwrap(), "ZYhello\n");
    drop(d);
    assert_eq!(fs::read_dir(&*dir).unwrap().count(), 1, "no temp file here");
    let prefix = format!(".myedit-{}-", std::process::id());
    let leftovers = fs::read_dir(shm)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
        .count();
    let _ = fs::remove_file(&real);
    assert_eq!(leftovers, 0, "nor next to the target");
}

/// Extended attributes come from the file a link points to.
#[test]
fn xattrs_are_read_from_the_link_target() {
    let dir = common::TempDir::new("xattr-link");
    let real = dir.join("real.txt");
    fs::write(&real, "hello\n").unwrap();
    if !set_xattr(&real, "user.myedit.tag", b"target") {
        eprintln!("user xattrs not supported: skipped");
        return;
    }
    let link = dir.join("link.txt");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let mut d = Document::open(&link).unwrap();
    d.insert(0, "x").unwrap();
    d.save_blocking().unwrap();
    assert_eq!(fs::read_to_string(&real).unwrap(), "xhello\n");
    assert_eq!(
        get_xattr(&real, "user.myedit.tag").as_deref(),
        Some(&b"target"[..])
    );
}

/// setuid/setgid bits and unusual modes survive a save: they are applied
/// after the data, and after the owner change that would clear them.
#[test]
fn special_mode_bits_survive_a_save() {
    let dir = common::TempDir::new("modes");
    // SAFETY: plain libc call.
    let root = unsafe { libc::geteuid() } == 0;
    for mode in [0o4755, 0o2750, 0o600, 0o640, 0o664] {
        let p = dir.join(format!("f{mode:o}"));
        fs::write(&p, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
        let mut d = Document::open(&p).unwrap();
        d.insert(0, "# x\n").unwrap();
        d.save_blocking().unwrap();
        let got = fs::metadata(&p).unwrap().mode() & 0o7777;
        if mode == 0o2750 && !root {
            // Without privileges setgid only sticks for our own groups.
            assert!(got == 0o2750 || got == 0o750, "{got:o}");
        } else {
            assert_eq!(got, mode, "{mode:o} became {got:o}");
        }
        assert_eq!(fs::read_to_string(&p).unwrap(), "# x\n#!/bin/sh\n");
    }
}

/// A writable file in a folder we cannot write to: no temp file can be
/// created next to it, so saving offers writing in place, which works and
/// keeps the file (owner included).
#[test]
fn read_only_folder_offers_in_place_save() {
    if let Some(p) = std::env::var_os("MYEDIT_RODIR_FILE") {
        // SAFETY: plain libc calls (this child process runs only this test).
        unsafe {
            assert_eq!(libc::setegid(65534), 0);
            assert_eq!(libc::seteuid(65534), 0);
        }
        let mut d = Document::open(&p).unwrap();
        d.insert(0, "x").unwrap();
        let e = d.save_blocking().unwrap_err();
        match SaveConflict::of(&e) {
            Some(SaveConflict::NeedsInPlace(why)) => assert!(why.contains("carpeta"), "{why}"),
            c => panic!("{c:?}: {e}"),
        }
        assert!(d.is_dirty() && d.can_undo());
        d.save_blocking_with(SaveOptions {
            method: SaveMethod::InPlace,
            ..Default::default()
        })
        .unwrap();
        assert!(!d.is_dirty());
        assert_eq!(fs::read_to_string(&p).unwrap(), "xabc\n");
        return;
    }
    // SAFETY: plain libc call.
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("needs root to act as another user: skipped");
        return;
    }
    let dir = common::TempDir::new("rodir");
    let sub = dir.join("ro");
    fs::create_dir(&sub).unwrap();
    let p = sub.join("f.txt");
    fs::write(&p, "abc\n").unwrap();
    std::os::unix::fs::chown(&p, Some(65534), Some(65534)).unwrap();
    fs::set_permissions(&*dir, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o755)).unwrap();
    let st = run_child(
        "read_only_folder_offers_in_place_save",
        &[("MYEDIT_RODIR_FILE", p.as_os_str())],
    );
    assert!(st.success(), "child: {st:?}");
    assert_eq!(fs::read_to_string(&p).unwrap(), "xabc\n");
    assert_eq!(fs::metadata(&p).unwrap().uid(), 65534, "owner kept");
    assert_eq!(fs::read_dir(&sub).unwrap().count(), 1, "no temp file");
}

/// In place into a file we may not write: refused up front, before the
/// document gives up its history for a staged copy.
#[test]
fn in_place_into_an_unwritable_file_is_refused_up_front() {
    let name = "in_place_into_an_unwritable_file_is_refused_up_front";
    let child = std::env::var_os("MYEDIT_RO_FILE");
    // SAFETY: plain libc calls.
    let root = unsafe { libc::geteuid() } == 0;
    if root && child.is_none() {
        // Root may write any file: run the check as "nobody".
        let dir = common::TempDir::new("inplace-ro");
        fs::set_permissions(&*dir, fs::Permissions::from_mode(0o777)).unwrap();
        let p = dir.join("ro.txt");
        fs::write(&p, "abc\n").unwrap();
        std::os::unix::fs::chown(&p, Some(65534), Some(65534)).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o444)).unwrap();
        let st = run_child(name, &[("MYEDIT_RO_FILE", p.as_os_str())]);
        assert!(st.success(), "child: {st:?}");
        assert_eq!(fs::read_to_string(&p).unwrap(), "abc\n");
        return;
    }
    let dir;
    let p = match child {
        Some(p) => {
            // SAFETY: plain libc calls (this child runs only this test).
            unsafe {
                assert_eq!(libc::setegid(65534), 0);
                assert_eq!(libc::seteuid(65534), 0);
            }
            std::path::PathBuf::from(p)
        }
        None => {
            dir = common::TempDir::new("inplace-ro-user");
            let p = dir.join("ro.txt");
            fs::write(&p, "abc\n").unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o444)).unwrap();
            p
        }
    };
    let files = fs::read_dir(p.parent().unwrap()).unwrap().count();
    let mut d = Document::open(&p).unwrap();
    d.insert(0, "x").unwrap();
    let e = d
        .save_blocking_with(SaveOptions {
            method: SaveMethod::InPlace,
            ..Default::default()
        })
        .unwrap_err();
    assert!(e.to_string().contains("No se puede escribir"), "{e}");
    assert!(d.is_dirty() && d.can_undo(), "history kept");
    assert_eq!(fs::read_to_string(&p).unwrap(), "abc\n");
    assert_eq!(fs::read_dir(p.parent().unwrap()).unwrap().count(), files);
}
