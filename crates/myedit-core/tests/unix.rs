//! Linux-specific file behaviour: files truncated under the mapping,
//! extended attributes and owners on save, files shared for writing.

#![cfg(target_os = "linux")]

use std::ffi::CString;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};

use myedit_core::Document;

mod common;

fn open_indexed(p: &Path) -> Document {
    let mut d = Document::open(p).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !d.line_count().complete {
        d.poll();
        assert!(Instant::now() < deadline, "indexing timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
    d
}

/// logrotate `copytruncate` (or any program shrinking the file) while the
/// document maps it: reads must not kill the process with SIGBUS.
#[test]
fn file_truncated_by_another_process_does_not_crash() {
    let dir = common::TempDir::new("truncated");
    let p = dir.join("app.log");
    let mut data = Vec::new();
    for i in 0..200_000 {
        data.extend_from_slice(format!("2026-11-28 line {i:06} something happened\n").as_bytes());
    }
    fs::write(&p, &data).unwrap();
    let d = open_indexed(&p);
    assert_eq!(
        d.line(150_000).as_deref(),
        Some("2026-11-28 line 150000 something happened")
    );
    // Another process truncates the file in place.
    fs::OpenOptions::new()
        .write(true)
        .open(&p)
        .unwrap()
        .set_len(1000)
        .unwrap();
    // Text that still exists reads normally; the vanished part reads as NULs.
    assert_eq!(
        d.line(0).as_deref(),
        Some("2026-11-28 line 000000 something happened")
    );
    let far = d.line(150_000).unwrap();
    assert!(far.chars().all(|c| c == '\0'), "{far:?}");
    let all = d.bytes(0..d.byte_len());
    assert_eq!(all.len(), data.len());
    assert!(all[4096..].iter().all(|&b| b == 0));
    // The document notices that the file changed on disk.
    assert!(d.check_external_change());
    // And a search over the whole document completes.
    let m = myedit_core::SearchQuery::plain("line 199999")
        .compile()
        .unwrap();
    assert_eq!(d.find_next(&m, 0), None);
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

#[test]
fn save_keeps_extended_attributes() {
    let dir = common::TempDir::new("xattr");
    let p = dir.join("notes.txt");
    fs::write(&p, "hello\n").unwrap();
    if !set_xattr(&p, "user.myedit.tag", b"keep me") {
        eprintln!("user xattrs not supported on {}: skipped", dir.display());
        return;
    }
    let mut d = Document::open(&p).unwrap();
    d.insert(0, "x").unwrap();
    d.save_blocking().unwrap();
    assert_eq!(fs::read_to_string(&p).unwrap(), "xhello\n");
    assert_eq!(
        get_xattr(&p, "user.myedit.tag").as_deref(),
        Some(&b"keep me"[..])
    );
}

#[test]
fn file_shared_for_writing_is_reported() {
    let dir = common::TempDir::new("shared");
    let p = dir.join("live.log");
    fs::write(&p, "a\nb\n").unwrap();
    let mut writer = fs::OpenOptions::new().append(true).open(&p).unwrap();
    let d = Document::open(&p).unwrap();
    assert!(d.shared_write());
    assert_eq!(d.line(1).as_deref(), Some("b"));
    writer.write_all(b"c\n").unwrap();
    drop(writer);
    let d2 = Document::open(&p).unwrap();
    assert!(!d2.shared_write());
}
