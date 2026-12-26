//! Byte and line ranges of huge files: locating a line range with a fast
//! forward scan, extracting a range, writing an edited range back into the
//! original file, and the fixed-width view of files without line breaks.

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use myedit_core::Encoding;

use crate::common::{msg, newline_bytes, sniff, Progress, ToolError, ToolResult};
use crate::lines::{align_cut, LineReader, Unit};

const CHUNK: usize = 8 << 20;

/// Size and modification time of a file, to notice that it changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStamp {
    pub len: u64,
    pub modified: Option<SystemTime>,
}

pub fn stamp(path: &Path) -> std::io::Result<FileStamp> {
    let m = fs::metadata(path)?;
    Ok(FileStamp {
        len: m.len(),
        modified: m.modified().ok(),
    })
}

/// Byte range covering `count` lines starting at line `first` (both
/// 0-based; `count == None` = up to the end of the file). Scans forward
/// with progress; line ends are the line feeds of the file's encoding.
pub fn lines_to_bytes(
    path: &Path,
    first: u64,
    count: Option<u64>,
    progress: &Progress,
) -> ToolResult<Range<u64>> {
    let sn = sniff(path)?;
    let unit = Unit::of(sn.encoding);
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    progress.set_total(len);
    progress.set_done(0);
    let last = count.map(|c| first.saturating_add(c)); // exclusive line index
    if count == Some(0) {
        return msg("El número de líneas debe ser mayor que cero");
    }
    let mut start = if first == 0 { Some(0) } else { None };
    let mut end = None;
    let mut seen = 0u64; // line feeds seen
    let mut buf = vec![0u8; CHUNK];
    let mut abs = 0u64;
    'scan: loop {
        progress.check()?;
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        let mut from = 0;
        while let Some(e) = crate::lines::find_eol(&chunk[from..], unit) {
            // `find_eol` aligns relative to its slice: only valid when
            // `from` keeps the parity (always even for UTF-16).
            let at = abs + (from + e) as u64;
            seen += 1;
            if start.is_none() && seen == first {
                start = Some(at);
            }
            if Some(seen) == last {
                end = Some(at);
                break 'scan;
            }
            from += e;
            if unit != Unit::Byte && from % 2 == 1 {
                from += 1;
            }
        }
        abs += n as u64;
        progress.set_done(abs);
    }
    // File ended: the unterminated last line counts as a line.
    let total_lines = if len > 0 && end.is_none() {
        // `seen` terminated lines plus the unterminated tail, if any.
        let tail_open = tail_is_open(path, unit, len)?;
        seen + tail_open as u64
    } else {
        seen
    };
    let Some(start) = start else {
        return msg(format!(
            "El archivo solo tiene {total_lines} líneas; no existe la línea {}",
            first + 1
        ));
    };
    if start >= len && first > 0 && first >= total_lines {
        return msg(format!(
            "El archivo solo tiene {total_lines} líneas; no existe la línea {}",
            first + 1
        ));
    }
    Ok(start..end.unwrap_or(len))
}

fn tail_is_open(path: &Path, unit: Unit, len: u64) -> ToolResult<bool> {
    let w = unit.width() as u64;
    if len < w {
        return Ok(len > 0);
    }
    let mut f = File::open(path)?;
    f.seek(SeekFrom::Start(len - w))?;
    let mut b = [0u8; 2];
    f.read_exact(&mut b[..w as usize])?;
    Ok(match unit {
        Unit::Byte => b[0] != b'\n',
        Unit::Utf16Le => b != [0x0A, 0x00],
        Unit::Utf16Be => b != [0x00, 0x0A],
    })
}

/// Copies `range` of `src` into the new file `dst`.
pub fn extract(src: &Path, range: Range<u64>, dst: &Path, progress: &Progress) -> ToolResult<u64> {
    let mut f = File::open(src)?;
    let len = f.metadata()?.len();
    let (start, end) = (range.start.min(len), range.end.min(len));
    f.seek(SeekFrom::Start(start))?;
    let mut w = BufWriter::with_capacity(1 << 20, crate::create_fresh(dst)?);
    progress.set_total(end - start);
    progress.set_done(0);
    copy_n(&mut f, &mut w, end - start, progress)?;
    w.flush()?;
    Ok(end - start)
}

fn copy_n(
    r: &mut impl Read,
    w: &mut impl Write,
    mut n: u64,
    progress: &Progress,
) -> ToolResult<()> {
    let mut buf = vec![0u8; 1 << 20];
    while n > 0 {
        progress.check()?;
        let want = buf.len().min(n as usize);
        let got = r.read(&mut buf[..want])?;
        if got == 0 {
            return msg(
                "El archivo es más corto de lo esperado (¿lo ha modificado otro programa?)",
            );
        }
        w.write_all(&buf[..got])?;
        n -= got as u64;
        progress.add_done(got as u64);
    }
    Ok(())
}

/// How [`write_back`] updated the original.
#[derive(Debug, PartialEq, Eq)]
pub enum WriteBackKind {
    /// Same length: the bytes were overwritten in place, behind a journal
    /// of the old bytes (see [`recover_journal`]).
    InPlace,
    /// Different length: the file was rewritten and replaced atomically.
    Rewrite,
}

#[derive(Debug)]
pub struct WriteBack {
    pub kind: WriteBackKind,
    /// New byte range of the edited part inside the original.
    pub range: Range<u64>,
    pub stamp: FileStamp,
}

const JOURNAL_MAGIC: &[u8; 8] = b"MYEDJRN2";
/// Magic, start, length, file length, SHA-256 of the old bytes.
const JOURNAL_HEAD: u64 = 8 + 8 + 8 + 8 + 32;
/// The region is checked in blocks aligned to this many bytes of the file
/// (a disk sector: a crash leaves each one wholly old or wholly new).
const JOURNAL_BLOCK: u64 = 512;

/// Journal of an in-place write-back of `origin`: the bytes about to be
/// overwritten, kept next to it until the new bytes are on disk.
pub fn journal_path(origin: &Path) -> PathBuf {
    let mut name = origin
        .file_name()
        .map_or_else(Default::default, |n| n.to_os_string());
    name.push(".myedit-journal");
    origin.with_file_name(name)
}

/// The blocks of `start..end`: aligned to [`JOURNAL_BLOCK`] bytes of the
/// file (the first and last may be shorter).
fn journal_blocks(start: u64, end: u64) -> impl Iterator<Item = u64> {
    let mut at = start;
    std::iter::from_fn(move || {
        (at < end).then(|| {
            let next = ((at / JOURNAL_BLOCK) + 1) * JOURNAL_BLOCK;
            let len = next.min(end) - at;
            at += len;
            len
        })
    })
}

/// How many blocks [`journal_blocks`] gives, without walking them.
fn journal_block_count(start: u64, end: u64) -> u64 {
    if end <= start {
        0
    } else {
        (end - 1) / JOURNAL_BLOCK - start / JOURNAL_BLOCK + 1
    }
}

/// Short hash of one block (the first 8 bytes of its SHA-256).
fn block_hash(b: &[u8]) -> [u8; 8] {
    use sha2::{Digest, Sha256};
    Sha256::digest(b)[..8].try_into().unwrap()
}

/// Saves the bytes `range` of `origin` (`len` bytes long) in its journal,
/// with the SHA-256 of those old bytes and a hash of every block of the
/// new bytes (`new_data`, read from its current position and put back):
/// recovery then knows what the region looked like before and after.
/// Written under a temporary name, synced, then renamed, so a journal
/// under the final name is always complete.
pub fn write_journal(
    origin: &Path,
    range: Range<u64>,
    len: u64,
    new_data: &mut File,
) -> ToolResult<PathBuf> {
    use sha2::{Digest, Sha256};
    let jp = journal_path(origin);
    let tmp = jp.with_extension("myedit-journal-tmp");
    let n = range.end - range.start;
    let mut run = || -> ToolResult<()> {
        let mut w = BufWriter::with_capacity(1 << 20, myedit_core::replace_private(&tmp)?);
        w.write_all(JOURNAL_MAGIC)?;
        w.write_all(&range.start.to_le_bytes())?;
        w.write_all(&n.to_le_bytes())?;
        w.write_all(&len.to_le_bytes())?;
        w.write_all(&[0u8; 32])?; // SHA-256 of the old bytes, below
                                  // Never cancelled: a half-written journal is useless.
        let back = new_data.stream_position()?;
        let mut buf = vec![0u8; JOURNAL_BLOCK as usize];
        for b in journal_blocks(range.start, range.end) {
            let b = &mut buf[..b as usize];
            new_data.read_exact(b)?;
            w.write_all(&block_hash(b))?;
        }
        new_data.seek(SeekFrom::Start(back))?;
        let mut src = File::open(origin)?;
        src.seek(SeekFrom::Start(range.start))?;
        let mut sha = Sha256::new();
        let mut left = n;
        let mut big = vec![0u8; 1 << 20];
        while left > 0 {
            let k = big.len().min(left as usize);
            src.read_exact(&mut big[..k])?;
            sha.update(&big[..k]);
            w.write_all(&big[..k])?;
            left -= k as u64;
        }
        let mut f = w.into_inner().map_err(|e| e.into_error())?;
        f.seek(SeekFrom::Start(32))?;
        f.write_all(&sha.finalize())?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, &jp)?;
        Ok(())
    };
    run().inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    Ok(jp)
}

/// What [`recover_journal`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Journal {
    /// No journal.
    None,
    /// The region was half written (each block old or new): the old bytes
    /// were put back.
    Restored,
    /// The region was wholly old (nothing written) or wholly new (the
    /// write finished): nothing to put back, the journal was removed.
    Clean,
    /// The journal was removed without being applied, because it is
    /// damaged or the region no longer matches it (changed afterwards): a
    /// warning for the user.
    Discarded(String),
}

/// Plays back the journal of `origin` left by an in-place write-back that
/// did not finish (crash, power loss, I/O error), but only when it still
/// describes the file: same length and every block of the region equal to
/// either its old bytes or its new bytes. A region changed since (another
/// program, a later save) is never overwritten: the journal is discarded
/// with a warning. The journal is deleted in every case but an I/O error.
pub fn recover_journal(origin: &Path) -> ToolResult<Journal> {
    if Writing::active(origin) {
        // Its journal is live: playing it back now would undo part of a
        // write in progress.
        return msg(format!(
            "Se está escribiendo un rango en «{}» ahora mismo; inténtalo cuando termine",
            origin.display()
        ));
    }
    play_journal(origin, false)
}

/// Files this process is writing in place right now (their journals are
/// live). Held for the length of [`write_in_place`].
struct Writing(PathBuf);

static WRITING: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

impl Writing {
    fn key(p: &Path) -> PathBuf {
        fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
    }

    fn start(p: &Path) -> Writing {
        let k = Self::key(p);
        WRITING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(k.clone());
        Writing(k)
    }

    fn active(p: &Path) -> bool {
        let k = Self::key(p);
        WRITING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&k)
    }
}

impl Drop for Writing {
    fn drop(&mut self) {
        let mut w = WRITING.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = w.iter().position(|p| *p == self.0) {
            w.remove(i);
        }
    }
}

/// [`recover_journal`]; `ours`: right after our own write failed (nobody
/// else wrote meanwhile, and the failure may have cut a block anywhere),
/// so the old bytes go back whatever the region holds.
fn play_journal(origin: &Path, ours: bool) -> ToolResult<Journal> {
    use sha2::{Digest, Sha256};
    let jp = journal_path(origin);
    let _ = fs::remove_file(jp.with_extension("myedit-journal-tmp"));
    let mut j = match File::open(&jp) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Journal::None),
        Err(e) => return Err(e.into()),
    };
    let discard = |j: File, why: &str| -> ToolResult<Journal> {
        drop(j);
        fs::remove_file(&jp)?;
        Ok(Journal::Discarded(format!(
            "Se ha descartado el diario de una escritura de rango interrumpida de «{}» sin aplicarlo: {why}",
            origin.display()
        )))
    };
    let mut head = [0u8; JOURNAL_HEAD as usize];
    if j.read_exact(&mut head).is_err() || &head[..8] != JOURNAL_MAGIC {
        return discard(j, "está dañado o es de otra versión");
    }
    let word = |i: usize| u64::from_le_bytes(head[i..i + 8].try_into().unwrap());
    let (start, n, len) = (word(8), word(16), word(24));
    let old_sha: [u8; 32] = head[32..64].try_into().unwrap();
    // Sizes checked arithmetically (a damaged header may hold anything).
    let Some(end) = start.checked_add(n) else {
        return discard(j, "está dañado");
    };
    let nblocks = journal_block_count(start, end);
    let expected = nblocks
        .checked_mul(8)
        .and_then(|h| h.checked_add(JOURNAL_HEAD))
        .and_then(|h| h.checked_add(n));
    if expected != Some(j.metadata()?.len()) {
        return discard(j, "está dañado");
    }
    let flen = fs::metadata(origin)?.len();
    if flen != len || end > len {
        return discard(j, "el archivo ha cambiado de tamaño desde entonces");
    }
    // Check every block before touching anything. Each block of the file
    // is old (as before the write), new (as the write left it), both (the
    // write did not change it) or neither (changed by something else).
    // Hashes and old bytes are streamed side by side from the journal.
    let mut hashes = std::io::BufReader::new(File::open(&jp)?);
    hashes.seek(SeekFrom::Start(JOURNAL_HEAD))?;
    j.seek(SeekFrom::Start(JOURNAL_HEAD + nblocks * 8))?;
    let mut olds = std::io::BufReader::with_capacity(1 << 16, &mut j);
    let mut f = std::io::BufReader::with_capacity(1 << 16, File::open(origin)?);
    f.seek(SeekFrom::Start(start))?;
    let (mut old_buf, mut cur) = (vec![0u8; 512], vec![0u8; 512]);
    let mut h = [0u8; 8];
    let mut sha = Sha256::new();
    let (mut old_only, mut new_only) = (0u64, 0u64);
    for b in journal_blocks(start, end) {
        let (o, c) = (&mut old_buf[..b as usize], &mut cur[..b as usize]);
        olds.read_exact(o)?;
        f.read_exact(c)?;
        hashes.read_exact(&mut h)?;
        sha.update(&*o);
        let is_old = o == c;
        // After our own failed write any change is ours.
        let is_new = if ours { !is_old } else { block_hash(c) == h };
        match (is_old, is_new) {
            (true, true) => {}
            (true, false) => old_only += 1,
            (false, true) => new_only += 1,
            (false, false) => {
                drop((f, olds, hashes));
                return discard(
                    j,
                    "el contenido de esa zona ha cambiado después (no coincide ni con el anterior ni con el nuevo); se ha dejado el archivo como está",
                );
            }
        }
    }
    drop((f, olds, hashes));
    if sha.finalize()[..] != old_sha {
        return discard(j, "está dañado");
    }
    // Torn: some blocks still old, some already new. Otherwise the write
    // never started or finished (blocks the write did not change count
    // for both): nothing to undo. Our own failed write is undone whenever
    // it changed something.
    let torn = new_only > 0 && (old_only > 0 || ours);
    if !torn {
        drop(j);
        fs::remove_file(&jp)?;
        return Ok(Journal::Clean);
    }
    j.seek(SeekFrom::Start(JOURNAL_HEAD + nblocks * 8))?;
    let mut f = OpenOptions::new().write(true).open(origin)?;
    f.seek(SeekFrom::Start(start))?;
    copy_n(&mut j, &mut f, n, &Progress::default())?;
    f.sync_all()?;
    drop(f);
    drop(j);
    fs::remove_file(&jp)?;
    Ok(Journal::Restored)
}

#[cfg(test)]
thread_local! {
    /// Fault injection for the tests: 1 = cancel when the in-place write
    /// starts, 2 = fail halfway through it.
    static IN_PLACE_HOOK: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

/// Overwrites `old` of `origin` with `new_data`, crash-safe: the old bytes
/// go to a journal first (synced), the write itself is not cancellable,
/// and on any failure the journal is played back. A crash leaves the
/// journal for [`recover_journal`].
fn write_in_place(
    origin: &Path,
    old: Range<u64>,
    file_len: u64,
    nd: &mut File,
    progress: &Progress,
) -> ToolResult<()> {
    progress.check()?;
    let n = old.end - old.start;
    let _writing = Writing::start(origin);
    let jp = write_journal(origin, old.clone(), file_len, nd)?;
    let mut write = || -> ToolResult<()> {
        #[cfg(test)]
        if IN_PLACE_HOOK.with(|h| h.get()) == 1 {
            progress.cancel();
        }
        let mut f = OpenOptions::new().write(true).open(origin)?;
        f.seek(SeekFrom::Start(old.start))?;
        #[cfg(test)]
        if IN_PLACE_HOOK.with(|h| h.get()) == 2 {
            copy_n(nd, &mut f, n / 2, &Progress::default())?;
            f.sync_all()?;
            return msg("fallo simulado");
        }
        // Progress is reported but cancelling is ignored from here on.
        let mut left = n;
        let mut buf = vec![0u8; 1 << 20];
        let mut at = old.start;
        while left > 0 {
            // Chunks end on block boundaries of the file, as the journal's
            // blocks do.
            let to_boundary = (buf.len() as u64 - at % JOURNAL_BLOCK) as usize;
            let want = to_boundary.min(left as usize);
            let got = nd.read(&mut buf[..want])?;
            at += got as u64;
            if got == 0 {
                return msg("El texto del rango es más corto de lo esperado");
            }
            f.write_all(&buf[..got])?;
            left -= got as u64;
            progress.add_done(got as u64);
        }
        f.sync_all()?;
        Ok(())
    };
    match write() {
        Ok(()) => {
            let _ = fs::remove_file(&jp);
            Ok(())
        }
        Err(e) => match play_journal(origin, true) {
            Ok(Journal::Discarded(w)) => Err(ToolError::Msg(format!("{e}\n\n{w}"))),
            Ok(_) => Err(e),
            Err(r) => Err(ToolError::Msg(format!(
                "{e}\n\nNo se pudo restaurar el original ({r}); el diario «{}» guarda los bytes originales y se aplicará la próxima vez que se abra o guarde el rango",
                jp.display()
            ))),
        },
    }
}

/// Writes the contents of `new_data` over `old` (a range of `origin`).
/// Refuses when the original changed since `expected` was taken, and after
/// playing back a journal left by an interrupted earlier write. Same length:
/// overwrites in place behind a journal ([`write_in_place`]). Otherwise
/// streams prefix + new data + suffix into a temporary file next to the
/// original, syncs it and replaces the original.
pub fn write_back(
    origin: &Path,
    old: Range<u64>,
    expected: &FileStamp,
    new_data: &Path,
    progress: &Progress,
) -> ToolResult<WriteBack> {
    match recover_journal(origin)? {
        Journal::Restored => return msg("Una escritura anterior del rango quedó a medias y se ha restaurado el contenido original del archivo; no se guarda: vuelve a abrir el rango"),
        Journal::Discarded(w) => return msg(format!("{w}. No se guarda: vuelve a abrir el rango")),
        Journal::None | Journal::Clean => {}
    }
    let now = stamp(origin)?;
    if now != *expected {
        return msg("El archivo original ha cambiado desde que se abrió el rango; no se guarda para no pisar esos cambios");
    }
    let new_len = fs::metadata(new_data)?.len();
    let old_len = old.end - old.start;
    let mut nd = File::open(new_data)?;
    if new_len == old_len {
        progress.set_total(new_len);
        progress.set_done(0);
        write_in_place(origin, old.clone(), now.len, &mut nd, progress)?;
        return Ok(WriteBack {
            kind: WriteBackKind::InPlace,
            range: old.start..old.start + new_len,
            stamp: stamp(origin)?,
        });
    }
    let total = now.len - old_len + new_len;
    progress.set_total(total);
    progress.set_done(0);
    // Through the core's safe-save path: temp file next to the original
    // (attributes, creation time and permissions carried over), synced,
    // then renamed over it; the original is untouched on any failure.
    let mut failed: Option<ToolError> = None;
    let r = myedit_core::replace_file_with(origin, |out| {
        let mut copy = || -> ToolResult<()> {
            let mut src = File::open(origin)?;
            let mut w = BufWriter::with_capacity(1 << 20, &mut *out);
            copy_n(&mut src, &mut w, old.start, progress)?;
            copy_n(&mut nd, &mut w, new_len, progress)?;
            src.seek(SeekFrom::Start(old.end))?;
            copy_n(&mut src, &mut w, now.len - old.end, progress)?;
            w.flush()?;
            // Another program may have written meanwhile.
            if stamp(origin)? != now {
                return msg("El archivo original cambió mientras se guardaba; no se ha modificado");
            }
            Ok(())
        };
        copy().map_err(|e| {
            let io = std::io::Error::other(e.to_string());
            failed = Some(e);
            io
        })
    });
    if let Some(e) = failed {
        return Err(e);
    }
    r?;
    Ok(WriteBack {
        kind: WriteBackKind::Rewrite,
        range: old.start..old.start + new_len,
        stamp: stamp(origin)?,
    })
}

/// Copies `src` into `dst` breaking it into lines of `width` bytes
/// (whole characters; lines that already end are respected). Returns the
/// number of lines written.
pub fn fixed_width_copy(
    src: &Path,
    dst: &Path,
    width: usize,
    progress: &Progress,
) -> ToolResult<u64> {
    if width < 4 {
        return msg("El ancho mínimo es de 4 bytes");
    }
    let sn = sniff(src)?;
    let enc = sn.encoding;
    let unit = Unit::of(enc);
    let nl = newline_bytes(enc, false);
    let width = if unit == Unit::Byte {
        width
    } else {
        width & !1
    };
    let mut f = File::open(src)?;
    let len = f.metadata()?.len();
    let mut w = BufWriter::with_capacity(1 << 20, File::create(dst)?);
    if sn.bom {
        let mut bom = vec![0u8; sn.bom_len];
        f.read_exact(&mut bom)?;
        w.write_all(&bom)?;
    }
    progress.set_total(len);
    progress.set_done(sn.bom_len as u64);
    let mut rd = LineReader::new(f, unit);
    let mut col = 0usize; // bytes of the current output line
    let mut lines = 0u64;
    while let Some(p) = rd.next_piece()? {
        progress.check()?;
        let data = rd.bytes(&p);
        // The line terminator (and a CR before it) is not content.
        let tail = if p.ends_line {
            terminator_len(data, enc)
        } else {
            0
        };
        let content = &data[..data.len() - tail];
        let mut off = 0;
        while off < content.len() {
            let room = width - col;
            let rest = &content[off..];
            if rest.len() <= room {
                w.write_all(rest)?;
                col += rest.len();
                break;
            }
            let mut cut = align_cut(enc, rest, room);
            if cut == 0 {
                if col > 0 {
                    w.write_all(&nl)?;
                    lines += 1;
                    col = 0;
                    continue;
                }
                cut = align_cut(enc, rest, rest.len().min(4)).max(1);
            }
            w.write_all(&rest[..cut])?;
            w.write_all(&nl)?;
            lines += 1;
            off += cut;
            col = 0;
        }
        if p.ends_line {
            w.write_all(&data[data.len() - tail..])?;
            lines += 1;
            col = 0;
        }
        progress.set_done(sn.bom_len as u64 + rd.consumed());
    }
    if col > 0 {
        lines += 1;
    }
    w.flush()?;
    Ok(lines)
}

fn terminator_len(data: &[u8], enc: Encoding) -> usize {
    match Unit::of(enc) {
        Unit::Byte => {
            if data.len() >= 2 && data[data.len() - 2] == b'\r' {
                2
            } else {
                1
            }
        }
        Unit::Utf16Le => {
            if data.len() >= 4 && data[data.len() - 4..data.len() - 2] == [0x0D, 0x00] {
                4
            } else {
                2
            }
        }
        Unit::Utf16Be => {
            if data.len() >= 4 && data[data.len() - 4..data.len() - 2] == [0x00, 0x0D] {
                4
            } else {
                2
            }
        }
    }
}

/// Error for a range given the wrong way round or empty.
pub fn check_range(start: u64, end: u64, len: u64) -> ToolResult<Range<u64>> {
    if start >= len && len > 0 {
        return Err(ToolError::Msg(format!(
            "El inicio ({start}) está después del final del archivo ({len} bytes)"
        )));
    }
    if end <= start {
        return msg("El final debe ser mayor que el inicio");
    }
    Ok(start..end.min(len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("myedit-ft-range-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn line_ranges() {
        let d = tmp("lines");
        let p = d.join("a.txt");
        fs::write(&p, "l0\nl1\r\nl2\nl3").unwrap();
        let pr = Progress::new();
        let r = lines_to_bytes(&p, 1, Some(2), &pr).unwrap();
        assert_eq!(
            &fs::read(&p).unwrap()[r.start as usize..r.end as usize],
            b"l1\r\nl2\n"
        );
        let r = lines_to_bytes(&p, 0, Some(1), &pr).unwrap();
        assert_eq!(r, 0..3);
        let r = lines_to_bytes(&p, 3, None, &pr).unwrap();
        assert_eq!(r, 10..12);
        assert!(lines_to_bytes(&p, 9, Some(1), &pr).is_err());
        // Past the end of the lines requested: up to the end of the file.
        let r = lines_to_bytes(&p, 2, Some(50), &pr).unwrap();
        assert_eq!(r.end, 12);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn write_back_same_length_in_place() {
        let d = tmp("inplace");
        let o = d.join("o.txt");
        fs::write(&o, "aaaBBBccc").unwrap();
        let st = stamp(&o).unwrap();
        let n = d.join("new.txt");
        fs::write(&n, "XYZ").unwrap();
        let r = write_back(&o, 3..6, &st, &n, &Progress::new()).unwrap();
        assert_eq!(r.kind, WriteBackKind::InPlace);
        assert_eq!(fs::read_to_string(&o).unwrap(), "aaaXYZccc");
        let _ = fs::remove_dir_all(&d);
    }

    /// In-place write-back is crash-safe: a journal of the old bytes is
    /// played back after a failure halfway through (or a crash, simulated
    /// with a leftover journal), and cancelling mid-write is ignored.
    #[test]
    fn in_place_write_back_is_journaled() {
        let d = tmp("journal");
        let o = d.join("o.txt");
        let n = d.join("new.txt");
        fs::write(&n, "XYZW").unwrap();
        // Failure halfway: the original comes back intact, no journal left.
        fs::write(&o, "aaaBBBBccc").unwrap();
        let st = stamp(&o).unwrap();
        IN_PLACE_HOOK.with(|h| h.set(2));
        let r = write_back(&o, 3..7, &st, &n, &Progress::new());
        IN_PLACE_HOOK.with(|h| h.set(0));
        assert!(r.is_err());
        assert_eq!(fs::read_to_string(&o).unwrap(), "aaaBBBBccc");
        assert!(!journal_path(&o).exists());
        // Cancel requested once the overwrite started: it still completes.
        let st = stamp(&o).unwrap();
        let pr = Progress::new();
        IN_PLACE_HOOK.with(|h| h.set(1));
        let r = write_back(&o, 3..7, &st, &n, &pr);
        IN_PLACE_HOOK.with(|h| h.set(0));
        assert!(pr.is_cancelled());
        assert_eq!(r.unwrap().kind, WriteBackKind::InPlace);
        assert_eq!(fs::read_to_string(&o).unwrap(), "aaaXYZWccc");
        assert!(!journal_path(&o).exists());
        // Crash after the journal and part of the write (the first
        // block new, the rest old): recovered.
        let journal = |o: &Path, at: Range<u64>, new: &[u8]| {
            let nf = d.join("nd.bin");
            fs::write(&nf, new).unwrap();
            let len = fs::metadata(o).unwrap().len();
            write_journal(o, at, len, &mut File::open(&nf).unwrap()).unwrap();
        };
        let old: Vec<u8> = (0..2000u32).map(|i| b'a' + (i % 26) as u8).collect();
        let new: Vec<u8> = (0..1500u32).map(|i| b'A' + (i % 26) as u8).collect();
        let mut torn = old.clone();
        torn[300..512].copy_from_slice(&new[..212]);
        fs::write(&o, &old).unwrap();
        journal(&o, 300..1800, &new);
        fs::write(&o, &torn).unwrap();
        // While this process writes the file (here, through another
        // spelling of its path) its journal is live and never played back.
        let w = Writing::start(&d.join(".").join("o.txt"));
        assert!(recover_journal(&o).is_err());
        assert_eq!(fs::read(&o).unwrap(), torn);
        assert!(journal_path(&o).exists());
        drop(w);
        assert_eq!(recover_journal(&o).unwrap(), Journal::Restored);
        assert_eq!(fs::read(&o).unwrap(), old);
        assert_eq!(
            recover_journal(&o).unwrap(),
            Journal::None,
            "journal consumed"
        );
        // Write finished but the journal was not deleted: nothing undone.
        let mut done = old.clone();
        done[300..1800].copy_from_slice(&new);
        journal(&o, 300..1800, &new);
        fs::write(&o, &done).unwrap();
        assert_eq!(recover_journal(&o).unwrap(), Journal::Clean);
        assert_eq!(fs::read(&o).unwrap(), done);
        // Stale journal: the region was edited afterwards (same length).
        // It is discarded with a warning and never overwrites the edit.
        fs::write(&o, &old).unwrap();
        journal(&o, 300..1800, &new);
        let mut later = torn.clone();
        later[1000..1004].copy_from_slice(b"EDIT");
        fs::write(&o, &later).unwrap();
        match recover_journal(&o).unwrap() {
            Journal::Discarded(w) => assert!(w.contains("ha cambiado"), "{w}"),
            r => panic!("{r:?}"),
        }
        assert_eq!(fs::read(&o).unwrap(), later);
        assert!(!journal_path(&o).exists());
        // ... and through a write-back (the range's "Guardar").
        fs::write(&o, "aaaXYZWccc").unwrap();
        journal(&o, 3..7, b"XYZW");
        fs::write(&o, "aaa!!ZWccc").unwrap();
        let st = stamp(&o).unwrap();
        let e = write_back(&o, 3..7, &st, &n, &Progress::new()).unwrap_err();
        assert!(e.to_string().contains("descartado"), "{e}");
        assert_eq!(fs::read_to_string(&o).unwrap(), "aaa!!ZWccc");
        // The next write-back plays a torn journal back first.
        fs::write(&o, &old).unwrap();
        journal(&o, 300..1800, &new);
        fs::write(&o, &torn).unwrap();
        let st = stamp(&o).unwrap();
        assert!(write_back(&o, 300..1800, &st, &n, &Progress::new()).is_err());
        assert_eq!(fs::read(&o).unwrap(), old);
        // A damaged journal or one of another size is discarded.
        fs::write(journal_path(&o), b"MYEDJRN2garbage").unwrap();
        assert!(matches!(
            recover_journal(&o).unwrap(),
            Journal::Discarded(_)
        ));
        assert_eq!(fs::read(&o).unwrap(), old);
        journal(&o, 300..1800, &new);
        fs::write(&o, &old[..1999]).unwrap();
        assert!(matches!(
            recover_journal(&o).unwrap(),
            Journal::Discarded(_)
        ));
        // A header with a huge length: rejected at once, no hang.
        fs::write(&o, &old).unwrap();
        let mut h = b"MYEDJRN2".to_vec();
        for v in [10u64, u64::MAX - 5, 2000] {
            h.extend_from_slice(&v.to_le_bytes());
        }
        h.extend_from_slice(&[0u8; 32]);
        fs::write(journal_path(&o), &h).unwrap();
        assert!(matches!(
            recover_journal(&o).unwrap(),
            Journal::Discarded(_)
        ));
        h[8..16].copy_from_slice(&1u64.to_le_bytes());
        h[16..24].copy_from_slice(&(u64::MAX / 2).to_le_bytes());
        fs::write(journal_path(&o), &h).unwrap();
        assert!(matches!(
            recover_journal(&o).unwrap(),
            Journal::Discarded(_)
        ));
        assert_eq!(fs::read(&o).unwrap(), old);
        // Blocks the write did not change (old == new) are neutral: a
        // crash after the write synced but before the journal went away
        // must not undo the finished save.
        let base: Vec<u8> = (0..2048u32).map(|i| b'a' + (i % 26) as u8).collect();
        let mut new2 = base.clone();
        new2[512..520].copy_from_slice(b"CHANGED1");
        new2[1536..1544].copy_from_slice(b"CHANGED2");
        fs::write(&o, &base).unwrap();
        journal(&o, 0..2048, &new2);
        fs::write(&o, &new2).unwrap(); // finished and synced
        assert_eq!(recover_journal(&o).unwrap(), Journal::Clean);
        assert_eq!(fs::read(&o).unwrap(), new2, "finished save kept");
        // Torn with neutral blocks around: block 1 new, block 3 old.
        fs::write(&o, &base).unwrap();
        journal(&o, 0..2048, &new2);
        let mut torn2 = base.clone();
        torn2[512..1024].copy_from_slice(&new2[512..1024]);
        fs::write(&o, &torn2).unwrap();
        assert_eq!(recover_journal(&o).unwrap(), Journal::Restored);
        assert_eq!(fs::read(&o).unwrap(), base);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn write_back_different_length_rewrites() {
        let d = tmp("rewrite");
        let o = d.join("o.txt");
        fs::write(&o, "aaaBBBccc").unwrap();
        let st = stamp(&o).unwrap();
        let n = d.join("new.txt");
        fs::write(&n, "123456").unwrap();
        let r = write_back(&o, 3..6, &st, &n, &Progress::new()).unwrap();
        assert_eq!(r.kind, WriteBackKind::Rewrite);
        assert_eq!(r.range, 3..9);
        assert_eq!(fs::read_to_string(&o).unwrap(), "aaa123456ccc");
        // The returned stamp is valid for a second write.
        fs::write(&n, "Q").unwrap();
        let r2 = write_back(&o, r.range.clone(), &r.stamp, &n, &Progress::new()).unwrap();
        assert_eq!(fs::read_to_string(&o).unwrap(), "aaaQccc");
        assert_eq!(r2.range, 3..4);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn write_back_refuses_changed_original() {
        let d = tmp("changed");
        let o = d.join("o.txt");
        fs::write(&o, "aaaBBBccc").unwrap();
        let st = stamp(&o).unwrap();
        fs::write(&o, "aaaBBBcccDDD").unwrap();
        let n = d.join("new.txt");
        fs::write(&n, "XYZ").unwrap();
        assert!(write_back(&o, 3..6, &st, &n, &Progress::new()).is_err());
        assert_eq!(fs::read_to_string(&o).unwrap(), "aaaBBBcccDDD");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn extract_and_fixed_width() {
        let d = tmp("fixed");
        let o = d.join("o.txt");
        fs::write(&o, "0123456789abcdef").unwrap();
        let e = d.join("e.txt");
        extract(&o, 4..10, &e, &Progress::new()).unwrap();
        assert_eq!(fs::read_to_string(&e).unwrap(), "456789");
        let f = d.join("f.txt");
        let n = fixed_width_copy(&o, &f, 6, &Progress::new()).unwrap();
        assert_eq!(fs::read_to_string(&f).unwrap(), "012345\n6789ab\ncdef");
        assert_eq!(n, 3);
        // Whole characters.
        fs::write(&o, "ééééé").unwrap();
        fixed_width_copy(&o, &f, 5, &Progress::new()).unwrap();
        let s = fs::read_to_string(&f).unwrap();
        assert!(s.lines().all(|l| l.len() <= 5), "{s:?}");
        assert_eq!(s.replace('\n', ""), "ééééé");
        let _ = fs::remove_dir_all(&d);
    }
}
