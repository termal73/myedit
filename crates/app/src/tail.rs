//! "Seguimiento" (tail / follow) of a growing file, typically a log.
//!
//! Only the bytes appended since the last poll are read: the file is
//! stat'ed, a few bytes are compared to detect a rotation (the head of the
//! file and the bytes just before the old end), and the new tail is read
//! with one seek and inserted at the end of the document, which is then
//! marked clean with no undo history (it is the file's content, not an
//! edit). The whole file is never re-read, except when it was truncated,
//! rotated or replaced, or when an append is larger than
//! [`MAX_APPEND_BACKLOG`]: then the caller reloads the document (mapped,
//! so reopening is cheap; indexing runs in the background).
//!
//! Documents not stored as UTF-8 (transcoded on open) cannot be appended
//! to byte by byte: for them every change of the file is a reload.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::SystemTime;

use myedit_core::{Document, Encoding};

/// Bytes of the head of the file compared on every growth (rotation).
const HEAD_BYTES: usize = 256;
/// Bytes before the old end compared on every growth (rewrites).
const SEAM_BYTES: usize = 64;
/// Most bytes appended per poll (the rest comes on the next polls).
pub const MAX_APPEND_PER_POLL: u64 = 8 << 20;
/// A larger growth since the last poll is loaded by a reload (mapped)
/// instead of being copied into memory.
pub const MAX_APPEND_BACKLOG: u64 = 64 << 20;
/// Bytes appended in memory since the last (re)load before a reload maps
/// the file again (bounded memory for logs followed for days).
pub const MAX_APPENDED_IN_MEMORY: u64 = 256 << 20;

/// Why the document must be reloaded from disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reload {
    /// The file is shorter than what was read: truncated.
    Truncated,
    /// Its head or the bytes before the old end changed: rotated, replaced
    /// or rewritten.
    Rotated,
    /// Too much new data for an in-memory append.
    Large,
    /// A document that is not UTF-8: any change reloads.
    Changed,
}

/// Result of one [`Tail::poll`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Nothing new.
    Idle,
    /// `bytes` were appended (`lines` line breaks among them).
    Appended { bytes: u64, lines: u64 },
    /// The document must be reloaded (then polling resumes by itself).
    Reload(Reload),
    /// The file does not exist (deleted, or moved and not recreated yet).
    Gone,
    /// The document is still loading (try again later).
    NotReady,
    /// The document has unsaved changes: following stops.
    Dirty,
}

/// Follow state of one tab.
#[derive(Debug, Default)]
pub struct Tail {
    /// Paused by the user: the file is not read.
    pub paused: bool,
    synced: bool,
    /// Byte length of the file already in the document.
    disk_len: u64,
    /// `doc.byte_len()` after the last append (a change means a reload or
    /// an edit happened meanwhile).
    doc_len: u64,
    head: Vec<u8>,
    seam: Vec<u8>,
    /// Non-UTF-8 documents: size and time of the file last loaded.
    stamp: Option<(u64, Option<SystemTime>)>,
    /// Bytes appended in memory since the last (re)load.
    pub in_memory: u64,
    /// Lines added since following started (status).
    pub new_lines: u64,
}

fn read_at(f: &mut File, at: u64, n: usize) -> std::io::Result<Vec<u8>> {
    f.seek(SeekFrom::Start(at))?;
    let mut v = Vec::with_capacity(n);
    f.take(n as u64).read_to_end(&mut v)?;
    Ok(v)
}

/// Length of an incomplete UTF-8 sequence at the end of `b` (0..=3).
fn incomplete_tail(b: &[u8]) -> usize {
    for back in 1..=b.len().min(4) {
        let c = b[b.len() - back];
        if c & 0xC0 == 0x80 {
            continue; // continuation byte
        }
        let need = match c {
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF7 => 4,
            _ => 1,
        };
        return if need > back { back } else { 0 };
    }
    0
}

fn stamp_of(path: &Path) -> Option<(u64, Option<SystemTime>)> {
    let m = fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()))
}

impl Tail {
    /// Whether appends are byte for byte (UTF-8 documents).
    pub fn appendable(doc: &Document) -> bool {
        doc.encoding() == Encoding::Utf8 && !doc.is_binary()
    }

    /// Forgets the position: the next poll re-syncs with the document
    /// (after a reload).
    pub fn resync(&mut self) {
        self.synced = false;
        self.in_memory = 0;
    }

    /// Reads what was appended to `path` since the last poll into `doc`.
    pub fn poll(&mut self, doc: &mut Document, path: &Path) -> Step {
        if self.paused {
            return Step::Idle;
        }
        if doc.is_dirty() {
            return Step::Dirty;
        }
        if doc.is_saving()
            || !matches!(
                doc.load_state(),
                myedit_core::LoadState::Ready | myedit_core::LoadState::Indexing { .. }
            )
        {
            return Step::NotReady;
        }
        let Ok(meta) = fs::metadata(path) else {
            return Step::Gone;
        };
        if !Self::appendable(doc) {
            let now = Some((meta.len(), meta.modified().ok()));
            if !self.synced {
                self.synced = true;
                self.stamp = now;
                // Changed between opening and following: load it now.
                return if doc.check_external_change() {
                    Step::Reload(Reload::Changed)
                } else {
                    Step::Idle
                };
            }
            if self.stamp != now {
                self.stamp = now;
                return Step::Reload(Reload::Changed);
            }
            return Step::Idle;
        }
        if self.synced && doc.byte_len() != self.doc_len {
            self.synced = false; // reloaded meanwhile
        }
        let len = meta.len();
        let Ok(mut f) = File::open(path) else {
            return Step::Idle; // locked for a moment: next poll
        };
        if !self.synced {
            let bom = if doc.has_bom() { 3 } else { 0 };
            let disk_len = doc.byte_len() + bom;
            if len < disk_len {
                return Step::Reload(Reload::Truncated);
            }
            // The end of the document must be the same bytes on disk.
            let k = (doc.byte_len().min(SEAM_BYTES as u64)) as usize;
            let mine = doc
                .bytes(doc.byte_len() - k as u64..doc.byte_len())
                .into_owned();
            match read_at(&mut f, disk_len - k as u64, k) {
                Ok(disk) if disk == mine => {}
                Ok(_) => return Step::Reload(Reload::Rotated),
                Err(_) => return Step::Idle,
            }
            let Ok(head) = read_at(&mut f, 0, HEAD_BYTES.min(disk_len as usize)) else {
                return Step::Idle;
            };
            self.head = head;
            self.seam = mine;
            self.disk_len = disk_len;
            self.doc_len = doc.byte_len();
            self.synced = true;
        }
        if len < self.disk_len {
            return Step::Reload(Reload::Truncated);
        }
        if len == self.disk_len {
            return Step::Idle;
        }
        // Same file? Its head and the bytes before the old end.
        let head = read_at(&mut f, 0, self.head.len().max(HEAD_BYTES.min(len as usize)));
        let Ok(head) = head else { return Step::Idle };
        if !head.starts_with(&self.head) {
            return Step::Reload(Reload::Rotated);
        }
        let seam_at = self.disk_len - self.seam.len() as u64;
        match read_at(&mut f, seam_at, self.seam.len()) {
            Ok(s) if s == self.seam => {}
            Ok(_) => return Step::Reload(Reload::Rotated),
            Err(_) => return Step::Idle,
        }
        if len - self.disk_len > MAX_APPEND_BACKLOG
            || self.in_memory + (len - self.disk_len).min(MAX_APPEND_PER_POLL)
                > MAX_APPENDED_IN_MEMORY
        {
            return Step::Reload(Reload::Large);
        }
        let want = (len - self.disk_len).min(MAX_APPEND_PER_POLL) as usize;
        let Ok(chunk) = read_at(&mut f, self.disk_len, want) else {
            return Step::Idle;
        };
        let cut = chunk.len() - incomplete_tail(&chunk);
        if cut == 0 {
            return Step::Idle; // half a character: next poll
        }
        let text = String::from_utf8_lossy(&chunk[..cut]);
        let at = doc.byte_len();
        if doc.insert(at, &text).is_err() {
            return Step::NotReady;
        }
        // The file's content, not an edit: no undo, not modified.
        doc.clear_undo();
        doc.mark_clean();
        if self.head.len() < HEAD_BYTES {
            self.head = head;
            self.head.truncate(HEAD_BYTES);
        }
        let mut seam = std::mem::take(&mut self.seam);
        seam.extend_from_slice(&chunk[..cut]);
        let drop = seam.len().saturating_sub(SEAM_BYTES);
        seam.drain(..drop);
        self.seam = seam;
        self.disk_len += cut as u64;
        self.doc_len = doc.byte_len();
        self.in_memory += cut as u64;
        let lines = memchr::memchr_iter(b'\n', &chunk[..cut]).count() as u64;
        self.new_lines += lines;
        Step::Appended {
            bytes: cut as u64,
            lines,
        }
    }

    /// Size and time of `path` (non-UTF-8 documents after a reload).
    pub fn note_reloaded(&mut self, path: &Path) {
        self.stamp = stamp_of(path);
        self.resync();
        self.synced = self.stamp.is_some();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn wait_ready(d: &mut Document) {
        for _ in 0..2000 {
            d.poll();
            if matches!(d.load_state(), myedit_core::LoadState::Ready) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("document not ready");
    }

    /// As following opens it: a local copy, so writers are not blocked.
    fn open(p: &Path) -> Document {
        let o = myedit_core::OpenOptions {
            force_local_copy: true,
            ..Default::default()
        };
        let mut d = Document::open_with(p, &o).unwrap();
        wait_ready(&mut d);
        d
    }

    fn temp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("myedit-tail-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d.join("app.log")
    }

    fn append(p: &Path, b: &[u8]) {
        let mut f = fs::OpenOptions::new().append(true).open(p).unwrap();
        f.write_all(b).unwrap();
    }

    #[test]
    fn appends_only_the_new_bytes() {
        let p = temp("append");
        fs::write(&p, "uno\ndos\n").unwrap();
        let mut d = open(&p);
        let mut t = Tail::default();
        assert_eq!(t.poll(&mut d, &p), Step::Idle);
        append(&p, b"tres\ncua");
        assert_eq!(t.poll(&mut d, &p), Step::Appended { bytes: 8, lines: 1 });
        assert_eq!(d.text(0..d.byte_len()), "uno\ndos\ntres\ncua");
        assert!(!d.is_dirty() && !d.can_undo());
        // Half a UTF-8 character waits for the rest.
        append(&p, &"ñ".as_bytes()[..1]);
        assert_eq!(t.poll(&mut d, &p), Step::Idle);
        append(&p, &"ñ".as_bytes()[1..]);
        append(&p, b"o\n");
        assert_eq!(t.poll(&mut d, &p), Step::Appended { bytes: 4, lines: 1 });
        assert_eq!(d.text(0..d.byte_len()), "uno\ndos\ntres\ncuaño\n");
        assert_eq!(t.new_lines, 2);
        // Paused: nothing is read.
        t.paused = true;
        append(&p, b"cinco\n");
        assert_eq!(t.poll(&mut d, &p), Step::Idle);
        t.paused = false;
        assert!(matches!(t.poll(&mut d, &p), Step::Appended { .. }));
        assert!(d.text(0..d.byte_len()).ends_with("cinco\n"));
    }

    #[test]
    fn truncation_rotation_deletion_and_edits() {
        let p = temp("rotate");
        fs::write(&p, "linea 1\nlinea 2\n").unwrap();
        let mut d = open(&p);
        let mut t = Tail::default();
        assert_eq!(t.poll(&mut d, &p), Step::Idle);
        // Truncated.
        fs::write(&p, "x\n").unwrap();
        assert_eq!(t.poll(&mut d, &p), Step::Reload(Reload::Truncated));
        // Rotated: a new, longer file at the same path.
        fs::write(&p, "otro archivo distinto\nmas largo que antes\n").unwrap();
        assert_eq!(t.poll(&mut d, &p), Step::Reload(Reload::Rotated));
        d.reload().unwrap();
        wait_ready(&mut d);
        assert_eq!(t.poll(&mut d, &p), Step::Idle); // re-synced
        append(&p, b"nueva\n");
        assert!(matches!(
            t.poll(&mut d, &p),
            Step::Appended { bytes: 6, .. }
        ));
        // Deleted.
        fs::remove_file(&p).unwrap();
        assert_eq!(t.poll(&mut d, &p), Step::Gone);
        fs::write(
            &p,
            "otro archivo distinto\nmas largo que antes\nnueva\nmas\n",
        )
        .unwrap();
        assert!(matches!(
            t.poll(&mut d, &p),
            Step::Appended { bytes: 4, .. }
        ));
        // An edit stops following.
        d.insert(0, "x").unwrap();
        assert_eq!(t.poll(&mut d, &p), Step::Dirty);
    }

    #[test]
    fn grown_before_following_is_detected() {
        let p = temp("grown");
        fs::write(&p, "a\n").unwrap();
        let mut d = open(&p);
        append(&p, b"b\n");
        let mut t = Tail::default();
        // The document ends where the file did: the rest is appended.
        assert_eq!(t.poll(&mut d, &p), Step::Appended { bytes: 2, lines: 1 });
        assert_eq!(d.text(0..d.byte_len()), "a\nb\n");
    }

    #[test]
    fn utf8_tails() {
        assert_eq!(incomplete_tail(b"abc"), 0);
        assert_eq!(incomplete_tail("añ".as_bytes()), 0);
        assert_eq!(incomplete_tail(&"€".as_bytes()[..2]), 2);
        assert_eq!(incomplete_tail(&"€".as_bytes()[..1]), 1);
        assert_eq!(incomplete_tail(&"😀".as_bytes()[..3]), 3);
        assert_eq!(incomplete_tail(b""), 0);
    }
}
