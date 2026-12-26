//! MD5, SHA-1, SHA-256 and CRC-32 of files, byte ranges and buffers.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;

use md5::Md5;
use sha1::Sha1;
use sha2::{Digest, Sha256};

use myedit_core::{Encoding, Snapshot, Transcoder};

use crate::common::{Progress, ToolResult};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Algo {
    Md5,
    Sha1,
    Sha256,
    Crc32,
}

impl Algo {
    pub const ALL: [Algo; 4] = [Algo::Md5, Algo::Sha1, Algo::Sha256, Algo::Crc32];

    pub fn name(self) -> &'static str {
        match self {
            Algo::Md5 => "MD5",
            Algo::Sha1 => "SHA-1",
            Algo::Sha256 => "SHA-256",
            Algo::Crc32 => "CRC32",
        }
    }
}

enum State {
    Md5(Md5),
    Sha1(Sha1),
    Sha256(Sha256),
    Crc32(crc32fast::Hasher),
}

/// Computes several checksums in one pass.
pub struct MultiHasher {
    states: Vec<(Algo, State)>,
}

impl MultiHasher {
    pub fn new(algos: &[Algo]) -> MultiHasher {
        let states = algos
            .iter()
            .map(|&a| {
                (
                    a,
                    match a {
                        Algo::Md5 => State::Md5(Md5::new()),
                        Algo::Sha1 => State::Sha1(Sha1::new()),
                        Algo::Sha256 => State::Sha256(Sha256::new()),
                        Algo::Crc32 => State::Crc32(crc32fast::Hasher::new()),
                    },
                )
            })
            .collect();
        MultiHasher { states }
    }

    pub fn update(&mut self, data: &[u8]) {
        for (_, s) in &mut self.states {
            match s {
                State::Md5(h) => h.update(data),
                State::Sha1(h) => h.update(data),
                State::Sha256(h) => h.update(data),
                State::Crc32(h) => h.update(data),
            }
        }
    }

    /// Lowercase hexadecimal digests in the order the algorithms were given.
    pub fn finish(self) -> Vec<(Algo, String)> {
        self.states
            .into_iter()
            .map(|(a, s)| {
                let hex = match s {
                    State::Md5(h) => to_hex(&h.finalize()),
                    State::Sha1(h) => to_hex(&h.finalize()),
                    State::Sha256(h) => to_hex(&h.finalize()),
                    State::Crc32(h) => format!("{:08x}", h.finalize()),
                };
                (a, hex)
            })
            .collect()
    }
}

impl Write for MultiHasher {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn to_hex(b: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        let _ = write!(s, "{x:02x}");
    }
    s
}

/// Checksums of a buffer.
pub fn hash_bytes(data: &[u8], algos: &[Algo]) -> Vec<(Algo, String)> {
    let mut h = MultiHasher::new(algos);
    h.update(data);
    h.finish()
}

/// Checksums of `range` of the file (the whole file when `None`).
pub fn hash_file(
    path: &Path,
    range: Option<Range<u64>>,
    algos: &[Algo],
    progress: &Progress,
) -> ToolResult<Vec<(Algo, String)>> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let r = range.unwrap_or(0..len);
    let (start, end) = (r.start.min(len), r.end.min(len));
    f.seek(SeekFrom::Start(start))?;
    progress.set_total(end - start);
    progress.set_done(0);
    let mut h = MultiHasher::new(algos);
    let mut buf = vec![0u8; 1 << 20];
    let mut left = end - start;
    while left > 0 {
        progress.check()?;
        let want = buf.len().min(left as usize);
        let n = f.read(&mut buf[..want])?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        left -= n as u64;
        progress.add_done(n as u64);
    }
    Ok(h.finish())
}

const WINDOW: u64 = 8 << 20;

/// Checksums of `range` of a document snapshot (its UTF-8 content).
pub fn hash_snapshot(
    snap: &Snapshot,
    range: Range<u64>,
    algos: &[Algo],
    progress: &Progress,
) -> ToolResult<Vec<(Algo, String)>> {
    let end = range.end.min(snap.len());
    let mut pos = range.start.min(end);
    progress.set_total(end - pos);
    progress.set_done(0);
    let mut h = MultiHasher::new(algos);
    while pos < end {
        progress.check()?;
        let to = (pos + WINDOW).min(end);
        h.update(&snap.bytes(pos..to));
        progress.add_done(to - pos);
        pos = to;
    }
    Ok(h.finish())
}

/// Result of comparing a saved file with the document it was saved from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verification {
    pub matches: bool,
    /// SHA-256 of the document content.
    pub expected: String,
    /// SHA-256 of the file content decoded the same way.
    pub actual: String,
    pub file_len: u64,
    /// Why they differ, when that is known.
    pub note: Option<String>,
}

/// Re-reads `path` and compares it with `snap` (what was saved, in `enc`,
/// with a BOM when `bom`): both are reduced to UTF-8 content and hashed
/// with SHA-256.
pub fn verify_saved(
    snap: &Snapshot,
    path: &Path,
    enc: Encoding,
    bom: bool,
    progress: &Progress,
) -> ToolResult<Verification> {
    let sha = [Algo::Sha256];
    let expected = hash_snapshot(snap, 0..snap.len(), &sha, progress)?
        .remove(0)
        .1;
    let mut f = File::open(path)?;
    let file_len = f.metadata()?.len();
    progress.set_total(snap.len() + file_len);
    progress.set_done(snap.len());
    let mut note = None;
    let mut head = vec![0u8; 4];
    let n = f.read(&mut head)?;
    head.truncate(n);
    let bom_bytes = enc.bom();
    let has_bom = !bom_bytes.is_empty() && head.starts_with(bom_bytes);
    if bom != has_bom && !bom_bytes.is_empty() {
        note = Some(if bom {
            "falta la marca BOM".to_string()
        } else {
            "el archivo tiene una marca BOM inesperada".to_string()
        });
    }
    f.seek(SeekFrom::Start(if has_bom {
        bom_bytes.len() as u64
    } else {
        0
    }))?;
    let mut h = MultiHasher::new(&sha);
    let mut buf = vec![0u8; 1 << 20];
    let mut tr = (enc != Encoding::Utf8).then(|| Transcoder::new(enc));
    loop {
        progress.check()?;
        let n = f.read(&mut buf)?;
        match &mut tr {
            Some(t) => t.feed(&buf[..n], n == 0, &mut h)?,
            None => h.update(&buf[..n]),
        }
        progress.add_done(n as u64);
        if n == 0 {
            break;
        }
    }
    let actual = h.finish().remove(0).1;
    let matches = actual == expected && note.is_none();
    if actual != expected && note.is_none() {
        note = Some(if enc == Encoding::Utf8 {
            "el contenido del archivo difiere del documento".to_string()
        } else {
            "el contenido difiere (puede haber caracteres que la codificación no representa)"
                .to_string()
        });
    }
    Ok(Verification {
        matches,
        expected,
        actual,
        file_len,
        note,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_vectors() {
        let r = hash_bytes(b"abc", &Algo::ALL);
        assert_eq!(r[0].1, "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(r[1].1, "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            r[2].1,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(r[3].1, "352441c2");
    }

    #[test]
    fn verifies_saved_files() {
        let dir = std::env::temp_dir().join(format!("myedit-ft-verify-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("v.txt");
        let mut doc = myedit_core::Document::from_text(
            "hola
ñandú
",
        );
        let snap = doc.snapshot();
        std::fs::write(
            &p,
            "hola
ñandú
",
        )
        .unwrap();
        let pr = Progress::new();
        let v = verify_saved(&snap, &p, Encoding::Utf8, false, &pr).unwrap();
        assert!(v.matches, "{v:?}");
        std::fs::write(
            &p,
            "hola
nandu
",
        )
        .unwrap();
        let v = verify_saved(&snap, &p, Encoding::Utf8, false, &pr).unwrap();
        assert!(!v.matches && v.note.is_some());
        // UTF-16LE with BOM.
        let mut data = vec![0xFF, 0xFE];
        for u in "hola
ñandú
"
        .encode_utf16()
        {
            data.extend_from_slice(&u.to_le_bytes());
        }
        std::fs::write(&p, data).unwrap();
        let v = verify_saved(&snap, &p, Encoding::Utf16Le, true, &pr).unwrap();
        assert!(v.matches, "{v:?}");
        let v = verify_saved(&snap, &p, Encoding::Utf16Le, false, &pr).unwrap();
        assert!(!v.matches);
        let h = hash_snapshot(&snap, 0..4, &[Algo::Crc32], &pr).unwrap();
        assert_eq!(h[0].1, hash_bytes(b"hola", &[Algo::Crc32])[0].1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_and_range() {
        let dir = std::env::temp_dir().join(format!("myedit-ft-hash-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.bin");
        std::fs::write(&p, b"xxabcyy").unwrap();
        let pr = Progress::new();
        let r = hash_file(&p, Some(2..5), &[Algo::Crc32], &pr).unwrap();
        assert_eq!(r[0].1, "352441c2");
        let all = hash_file(&p, None, &[Algo::Crc32], &pr).unwrap();
        assert_eq!(all[0].1, hash_bytes(b"xxabcyy", &[Algo::Crc32])[0].1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
