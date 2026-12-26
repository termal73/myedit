//! Sessions, hot exit and crash recovery: what is persisted and how.
//!
//! * `session.json` (in the data folder, see [`session_dir`]) lists the open
//!   tabs in order with their caret, scroll, pin and read-only state, and
//!   whether the last run ended cleanly.
//! * Each tab with unsaved changes has a recovery file (`*.rec`) with its
//!   content as an [`EditDelta`]: the ranges of the file on disk it still
//!   shows plus only the text that is not in the file. A 20 GB log with a
//!   few edits is recovered from a few hundred bytes; the file itself is
//!   never copied. The recovery file records a [`Fingerprint`] of the file
//!   (size, modification time and a hash of sampled blocks): if the file
//!   changed, the delta is refused instead of producing garbage.
//! * Untitled documents (and, as a fallback, documents whose file cannot
//!   serve as a base right now) store their full text, up to
//!   [`MAX_FULL_TEXT`].
//!
//! Recovery files are written by a background thread from document
//! snapshots ([`Saver`]); `session.json` is small and written directly.
//! All writes are atomic (temporary file + rename).

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::UNIX_EPOCH;

use myedit_core::{DeltaSeg, Document, EditDelta, Encoding, LineEnding, Snapshot};
use serde::{Deserialize, Serialize};

pub const SESSION_FILE: &str = "session.json";
const MAGIC: &[u8; 8] = b"MYEDREC1";
/// Untitled documents (or a fallback) larger than this are not recovered.
pub const MAX_FULL_TEXT: u64 = 64 << 20;
/// Blocks hashed by a [`Fingerprint`] (plus the last one).
const SAMPLE_BLOCKS: u64 = 16;
const SAMPLE_LEN: u64 = 4096;

/// Root of the settings and session folders in unit tests: a folder set
/// for the current thread ([`set_test_root`]) or one per test process;
/// never the user's.
#[cfg(test)]
pub fn test_root() -> PathBuf {
    TEST_ROOT
        .with(|r| r.borrow().clone())
        .unwrap_or_else(|| std::env::temp_dir().join(format!("myedit-unit-{}", std::process::id())))
}

#[cfg(test)]
thread_local! {
    static TEST_ROOT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Uses `dir` as the settings / session root for this test thread.
#[cfg(test)]
pub fn set_test_root(dir: &Path) {
    TEST_ROOT.with(|r| *r.borrow_mut() = Some(dir.to_path_buf()));
}

/// Folder of `session.json` and the recovery files.
#[cfg(test)]
pub fn session_dir() -> Option<PathBuf> {
    Some(test_root().join("session"))
}

/// Folder of `session.json` and the recovery files.
#[cfg(not(test))]
pub fn session_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("MyEdit").join("session"))
    }
    #[cfg(not(windows))]
    {
        crate::settings::config_dir().map(|d| d.join("session"))
    }
}

/// Identity of a file's content, checked before a delta is reapplied.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fingerprint {
    pub size: u64,
    /// Modification time, nanoseconds since 1970.
    pub mtime_ns: u64,
    /// FNV-1a of sampled blocks spread over the file.
    pub sample_hash: u64,
}

fn fnv_update(mut h: u64, bytes: &[u8]) -> u64 {
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Nanoseconds since 1970 of a modification time (0 when unknown), as a
/// [`Fingerprint`] records it.
fn mtime_ns(t: Option<std::time::SystemTime>) -> u64 {
    t.and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as u64)
}

impl Fingerprint {
    /// Whether this fingerprint describes the file a document recorded
    /// ([`Document::file_stamp`]: size and modification time when it read
    /// or saved it). A file read now that no longer matches is not the
    /// content the document's delta refers to.
    pub fn matches_stamp(&self, stamp: Option<(u64, Option<std::time::SystemTime>)>) -> bool {
        stamp.is_some_and(|(len, modified)| self.size == len && self.mtime_ns == mtime_ns(modified))
    }

    /// Reads the fingerprint of `path` (a few small reads, any file size).
    pub fn of(path: &Path) -> io::Result<Fingerprint> {
        let mut f = File::open(path)?;
        let meta = f.metadata()?;
        let size = meta.len();
        let mtime_ns = mtime_ns(meta.modified().ok());
        let mut h = fnv_update(0xcbf2_9ce4_8422_2325, &size.to_le_bytes());
        let mut buf = vec![0u8; SAMPLE_LEN as usize];
        let mut offsets: Vec<u64> = (0..SAMPLE_BLOCKS)
            .map(|i| size.saturating_sub(SAMPLE_LEN) / SAMPLE_BLOCKS.max(1) * i)
            .collect();
        offsets.push(size.saturating_sub(SAMPLE_LEN));
        offsets.dedup();
        for off in offsets {
            f.seek(SeekFrom::Start(off))?;
            let mut got = 0;
            while got < buf.len() {
                match f.read(&mut buf[got..])? {
                    0 => break,
                    n => got += n,
                }
            }
            h = fnv_update(h, &off.to_le_bytes());
            h = fnv_update(h, &buf[..got]);
        }
        Ok(Fingerprint {
            size,
            mtime_ns,
            sample_hash: h,
        })
    }
}

/// One tab of the session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TabState {
    pub path: Option<PathBuf>,
    /// Number of an untitled document ("Sin título 3").
    pub untitled: u32,
    pub caret: u64,
    pub anchor: u64,
    /// First visible line.
    pub top_line: u64,
    pub pinned: bool,
    pub read_only: bool,
    /// Encoding the file was explicitly reopened with ("Volver a abrir con
    /// codificación"), by name.
    pub open_encoding: Option<String>,
    /// Recovery file (in the session folder) holding unsaved changes.
    pub recovery: Option<String>,
    /// Highlighting language chosen for the tab (`rust`...; `None`: by
    /// extension).
    pub language: Option<String>,
    /// Bookmarks, on their text (bookmarks.rs).
    pub bookmarks: Vec<crate::bookmarks::SavedBookmark>,
    /// Folded regions of the (active) editor: header line, last hidden line.
    pub folds: Vec<(u64, u64)>,
    /// Tab group (0 left, 1 right).
    pub group: u8,
    /// Split window, if the tab had one.
    pub split: Option<SplitState>,
    /// Hex view caret, if the tab showed the hex view.
    pub hex: Option<u64>,
    /// Opened as raw bytes ("Abrir como binario" / reopened as binary).
    pub binary: bool,
    /// The tab is a byte / line range of a bigger file ("Abrir rango"):
    /// `path` is its working copy and this is where it is written back.
    pub range: Option<RangeState>,
}

/// What a range tab is a view of (filetools.rs `RangeInfo`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RangeState {
    /// The original file the range belongs to.
    pub origin: PathBuf,
    pub start: u64,
    pub end: u64,
    /// "Permitir editar el rango" was on.
    pub editable: bool,
    /// Size and modification time (ns since 1970) of the original when the
    /// range was read or last written back.
    pub origin_len: u64,
    pub origin_mtime_ns: Option<u64>,
    /// Saved into the working copy but not written back yet.
    pub unwritten: bool,
}

/// The second pane of a split tab in a session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SplitState {
    pub vertical: bool,
    /// Share of the first pane, in thousandths.
    pub ratio_permille: u32,
    /// The active editor was the second pane.
    pub active_second: bool,
    /// The passive pane's caret, first line and folds.
    pub caret: u64,
    pub top_line: u64,
    pub folds: Vec<(u64, u64)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionFile {
    pub version: u32,
    /// False while the app runs: still false at startup means it crashed.
    pub clean_exit: bool,
    pub active: usize,
    pub tabs: Vec<TabState>,
}

impl SessionFile {
    pub fn load(dir: &Path) -> Option<SessionFile> {
        let bytes = fs::read(dir.join(SESSION_FILE)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    pub fn save(&self, dir: &Path) -> io::Result<()> {
        fs::create_dir_all(dir)?;
        let json = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        write_atomic(&dir.join(SESSION_FILE), &json)
    }
}

/// Metadata of a recovery file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecoveryHeader {
    /// The document's file (`None`: untitled).
    pub path: Option<PathBuf>,
    /// Fingerprint of the file the delta refers to (`None`: the delta has
    /// no original ranges).
    pub fingerprint: Option<Fingerprint>,
    /// Encoding the file must be read with for the offsets to match.
    pub read_encoding: Option<String>,
    /// Encoding / BOM / line ending the document will be saved with.
    pub encoding: Option<String>,
    pub bom: bool,
    pub eol: Option<String>,
    pub original_len: Option<u64>,
    pub segments: u64,
    pub added: u64,
    /// The document was opened as raw bytes: the file must be reopened so
    /// for the offsets to match.
    pub binary: bool,
    /// An in-place save was overwriting `path` with this staged copy (the
    /// whole content, in `encoding`): if the file is restored from a crash
    /// the content comes from here, not from `path` (half written).
    pub staged: Option<PathBuf>,
}

impl RecoveryHeader {
    /// The recovery holds the whole text (no reference to any file).
    pub fn is_full_text(&self) -> bool {
        self.staged.is_none() && self.original_len.is_none()
    }
}

pub fn encoding_by_name(name: &str) -> Option<Encoding> {
    match name {
        "UTF-8" => Some(Encoding::Utf8),
        "UTF-16 LE" => Some(Encoding::Utf16Le),
        "UTF-16 BE" => Some(Encoding::Utf16Be),
        "Windows-1252" => Some(Encoding::Windows1252),
        _ => Encoding::from_label(name),
    }
}

pub fn eol_to_str(le: LineEnding) -> &'static str {
    match le {
        LineEnding::CrLf => "CRLF",
        LineEnding::Lf => "LF",
        LineEnding::Cr => "CR",
    }
}

pub fn eol_from_str(s: &str) -> Option<LineEnding> {
    match s {
        "CRLF" => Some(LineEnding::CrLf),
        "LF" => Some(LineEnding::Lf),
        "CR" => Some(LineEnding::Cr),
        _ => None,
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let mut f = myedit_core::replace_private(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
}

/// Writes a recovery file atomically (tests; the app writes through
/// [`write_recovery_ordered`]).
#[cfg(test)]
pub fn write_recovery(path: &Path, header: &RecoveryHeader, delta: &EditDelta) -> io::Result<()> {
    write_recovery_via(path, &path.with_extension("rec.tmp"), header, delta)
}

/// Last sequence number written to one tab's recovery file. Every writer
/// of that file (the background [`Saver`], the exit save and the in-place
/// save hook on the save thread) holds it around its write + rename, so
/// writes never interleave and an older one never lands after a newer one.
pub type RecGate = Arc<Mutex<u64>>;

/// Writes recovery file `path` as write number `seq` (allocated on the UI
/// thread, increasing) under `gate`: dropped (`Ok(false)`) if a write with
/// a higher number already landed. The temporary file is unique to the
/// write (`{uid}.rec.{seq}.tmp`).
pub fn write_recovery_ordered(
    gate: &RecGate,
    seq: u64,
    path: &Path,
    header: &RecoveryHeader,
    delta: &EditDelta,
) -> io::Result<bool> {
    let mut last = gate.lock().unwrap_or_else(|e| e.into_inner());
    if seq <= *last {
        return Ok(false);
    }
    let tmp = path.with_extension(format!("rec.{seq}.tmp"));
    let r = write_recovery_via(path, &tmp, header, delta);
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r?;
    *last = seq;
    Ok(true)
}

fn write_recovery_via(
    path: &Path,
    tmp: &Path,
    header: &RecoveryHeader,
    delta: &EditDelta,
) -> io::Result<()> {
    let mut h = header.clone();
    h.original_len = delta.original_len;
    h.segments = delta.segments.len() as u64;
    h.added = delta.added.len() as u64;
    let json = serde_json::to_vec(&h).map_err(io::Error::other)?;
    {
        let mut f = io::BufWriter::new(myedit_core::replace_private(tmp)?);
        f.write_all(MAGIC)?;
        f.write_all(&(json.len() as u32).to_le_bytes())?;
        f.write_all(&json)?;
        for s in &delta.segments {
            let (k, a, b) = match *s {
                DeltaSeg::Original { start, len } => (0u8, start, len),
                DeltaSeg::Added { len } => (1u8, len, 0),
            };
            f.write_all(&[k])?;
            f.write_all(&a.to_le_bytes())?;
            f.write_all(&b.to_le_bytes())?;
        }
        f.write_all(&delta.added)?;
        let f = f.into_inner().map_err(|e| e.into_error())?;
        f.sync_all()?;
    }
    fs::rename(tmp, path)
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

/// Reads a recovery file.
pub fn read_recovery(path: &Path) -> io::Result<(RecoveryHeader, EditDelta)> {
    let mut f = io::BufReader::new(File::open(path)?);
    let mut magic = [0u8; 8];
    f.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(bad("no es un archivo de recuperación de My Edit"));
    }
    let mut n = [0u8; 4];
    f.read_exact(&mut n)?;
    let hlen = u32::from_le_bytes(n) as usize;
    if hlen > 1 << 20 {
        return Err(bad("cabecera dañada"));
    }
    let mut json = vec![0u8; hlen];
    f.read_exact(&mut json)?;
    let header: RecoveryHeader =
        serde_json::from_slice(&json).map_err(|_| bad("cabecera dañada"))?;
    let mut segments = Vec::with_capacity(header.segments.min(1 << 24) as usize);
    let mut rec = [0u8; 17];
    let mut added_total = 0u64;
    for _ in 0..header.segments {
        f.read_exact(&mut rec)?;
        let a = u64::from_le_bytes(rec[1..9].try_into().expect("8 bytes"));
        let b = u64::from_le_bytes(rec[9..17].try_into().expect("8 bytes"));
        segments.push(match rec[0] {
            0 => DeltaSeg::Original { start: a, len: b },
            1 => {
                added_total += a;
                DeltaSeg::Added { len: a }
            }
            _ => return Err(bad("segmento dañado")),
        });
    }
    if added_total != header.added {
        return Err(bad("tamaño de texto añadido incoherente"));
    }
    let mut added = Vec::with_capacity(header.added.min(1 << 30) as usize);
    (&mut f).take(header.added).read_to_end(&mut added)?;
    if added.len() as u64 != header.added {
        return Err(bad("archivo de recuperación truncado"));
    }
    let delta = EditDelta {
        segments,
        added,
        original_len: header.original_len,
    };
    Ok((header, delta))
}

/// Why a recovery could not be applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoverError {
    /// The file changed (or vanished) since the delta was written.
    SourceChanged,
    /// The document cannot take the delta (wrong length, not loaded...).
    Mismatch(String),
}

impl std::fmt::Display for RecoverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RecoverError::SourceChanged => f.write_str(
                "el archivo ha cambiado en disco desde que se guardaron los cambios; no se pueden volver a aplicar sin riesgo",
            ),
            RecoverError::Mismatch(m) => write!(f, "{m}"),
        }
    }
}

/// Checks that the file a delta refers to is unchanged.
pub fn check_source(h: &RecoveryHeader) -> Result<(), RecoverError> {
    let (Some(fp), Some(path)) = (h.fingerprint, h.path.as_deref()) else {
        return Ok(());
    };
    match Fingerprint::of(path) {
        Ok(now) if now == fp => Ok(()),
        _ => Err(RecoverError::SourceChanged),
    }
}

/// Applies a recovered delta to `doc` (the file reopened, or a new empty
/// document for untitled ones) and restores its save settings. The source
/// is checked first; nothing changes on error.
pub fn apply_recovery(
    doc: &mut Document,
    h: &RecoveryHeader,
    delta: &EditDelta,
) -> Result<(), RecoverError> {
    check_source(h)?;
    doc.apply_edit_delta(delta)
        .map_err(|e| RecoverError::Mismatch(format!("no se pueden aplicar los cambios: {e}")))?;
    if let Some(enc) = h.encoding.as_deref().and_then(encoding_by_name) {
        doc.set_encoding(enc, h.bom);
    }
    if let Some(le) = h.eol.as_deref().and_then(eol_from_str) {
        doc.set_line_ending(le);
    }
    Ok(())
}

/// A recovery file to write: the header and a snapshot of the document.
pub struct RecoveryJob {
    /// The tab (id) and document version it saves, for the result.
    pub tab: u64,
    pub version: u64,
    pub file: PathBuf,
    pub header: RecoveryHeader,
    pub snapshot: Snapshot,
    /// The delta may reference the file (`header.fingerprint` is set);
    /// otherwise the full text is stored (if not too big).
    pub base_is_file: bool,
    /// Write number and the tab's [`RecGate`]: see
    /// [`write_recovery_ordered`].
    pub seq: u64,
    pub gate: RecGate,
}

impl RecoveryJob {
    /// Builds the delta (O(pieces + added text)) and writes the file
    /// (unless a newer write of the same file already landed). A delta is
    /// only written against a fingerprint of the document's own file
    /// ([`header_for`]); without one the full text is stored.
    pub fn run(self) -> io::Result<()> {
        let delta = if self.base_is_file && self.header.fingerprint.is_some() {
            self.snapshot.edit_delta()
        } else {
            let len = self.snapshot.len();
            if len > MAX_FULL_TEXT {
                return Err(io::Error::other(
                    "documento demasiado grande para recuperar",
                ));
            }
            EditDelta::from_text(&self.snapshot.bytes(0..len))
        };
        let mut header = self.header;
        if delta.original_len.is_none() {
            header.fingerprint = None;
        }
        write_recovery_ordered(&self.gate, self.seq, &self.file, &header, &delta).map(|_| ())
    }
}

/// Header for a document's recovery file. `base_is_file` is what
/// [`Document::delta_base_is_file`] said. The fingerprint is read now but
/// only kept if it describes the file the document read
/// ([`Document::file_stamp`]): a file replaced in between is not the
/// delta's base. `fingerprint: None` then means "store the full text".
pub fn header_for(
    doc: &Document,
    read_encoding: Option<Encoding>,
    base_is_file: bool,
) -> RecoveryHeader {
    let fingerprint = if base_is_file {
        doc.path()
            .and_then(|p| Fingerprint::of(p).ok())
            .filter(|fp| fp.matches_stamp(doc.file_stamp()))
    } else {
        None
    };
    RecoveryHeader {
        path: doc.path().map(Path::to_path_buf),
        fingerprint,
        read_encoding: read_encoding.map(|e| e.name().to_string()),
        encoding: Some(doc.encoding().name().to_string()),
        bom: doc.has_bom(),
        eol: Some(eol_to_str(doc.line_ending()).to_string()),
        binary: doc.is_binary(),
        ..Default::default()
    }
}

/// Outcome of one background recovery write: tab id, document version
/// and the error, if it failed.
pub type SaveResult = (u64, u64, Option<String>);

/// Background writer of recovery files: one batch at a time. Each write's
/// outcome is reported through [`Saver::take_results`].
#[derive(Default)]
pub struct Saver {
    running: Option<JoinHandle<()>>,
    results: Arc<Mutex<Vec<SaveResult>>>,
}

impl Saver {
    pub fn busy(&mut self) -> bool {
        match &self.running {
            Some(h) if !h.is_finished() => true,
            Some(_) => {
                if let Some(h) = self.running.take() {
                    let _ = h.join();
                }
                false
            }
            None => false,
        }
    }

    /// Starts writing `jobs` in the background (false if a batch is still
    /// running: try again later).
    pub fn start(&mut self, jobs: Vec<RecoveryJob>) -> bool {
        if self.busy() {
            return false;
        }
        let results = Arc::clone(&self.results);
        let spawned = std::thread::Builder::new()
            .name("myedit-recovery".into())
            .spawn(move || {
                for j in jobs {
                    let (tab, version) = (j.tab, j.version);
                    // A failed write keeps the previous recovery file.
                    let err = j.run().err().map(|e| e.to_string());
                    results
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((tab, version, err));
                }
            });
        match spawned {
            Ok(h) => {
                self.running = Some(h);
                true
            }
            Err(_) => false,
        }
    }

    /// Outcomes of the writes finished since the last call.
    pub fn take_results(&self) -> Vec<SaveResult> {
        std::mem::take(&mut *self.results.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Waits for the running batch (at exit).
    pub fn wait(&mut self) {
        if let Some(h) = self.running.take() {
            let _ = h.join();
        }
    }
}

/// Writes the recovery file of an in-place save about to overwrite
/// `header.path` with the staged copy `header.staged` (no delta: the staged
/// file holds the whole content), as write `seq` under the tab's `gate`
/// ([`write_recovery_ordered`]). True if it landed.
pub fn write_staged_recovery(
    gate: &RecGate,
    seq: u64,
    file: &Path,
    header: &RecoveryHeader,
) -> io::Result<bool> {
    write_recovery_ordered(gate, seq, file, header, &EditDelta::default())
}

/// Whether `name` is a recovery file of any kind: `{uid}.rec`, one kept
/// aside (`.rec.pendiente`, `.rec.rechazado`...) or a temporary one
/// (`.rec.tmp`, `.rec.{seq}.tmp`).
fn is_recovery_name(name: &str) -> bool {
    name.ends_with(".rec") || name.contains(".rec.")
}

/// Recovery files in `dir` (also the ones kept aside and temporary ones)
/// whose header refers to a staged copy: those copies must survive the
/// startup temp file cleanup.
pub fn referenced_staged_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    rd.flatten()
        .filter(|e| is_recovery_name(&e.file_name().to_string_lossy()))
        .filter_map(|e| read_recovery_header(&e.path()).ok()?.staged)
        .collect()
}

/// Reads only the header of a recovery file.
pub fn read_recovery_header(path: &Path) -> io::Result<RecoveryHeader> {
    let mut f = io::BufReader::new(File::open(path)?);
    let mut magic = [0u8; 8];
    f.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(bad("no es un archivo de recuperación de My Edit"));
    }
    let mut n = [0u8; 4];
    f.read_exact(&mut n)?;
    let hlen = u32::from_le_bytes(n) as usize;
    if hlen > 1 << 20 {
        return Err(bad("cabecera dañada"));
    }
    let mut json = vec![0u8; hlen];
    f.read_exact(&mut json)?;
    serde_json::from_slice(&json).map_err(|_| bad("cabecera dañada"))
}

/// Moves a recovery file the session referenced but could not use now out
/// of the way of [`remove_stale`] (never deleted: the changes stay on
/// disk). Returns where it is.
pub fn set_aside(path: &Path, suffix: &str) -> Option<PathBuf> {
    if !path.exists() {
        return None;
    }
    let mut to = path.with_extension(format!("rec.{suffix}"));
    let mut n = 1;
    while to.exists() {
        n += 1;
        to = path.with_extension(format!("rec.{suffix}{n}"));
    }
    fs::rename(path, &to).ok().map(|_| to)
}

/// Deletes recovery files in `dir` that the session does not reference
/// (`keep`: `{uid}.rec` names), with their temporary files
/// (`{uid}.rec.tmp`, `{uid}.rec.{seq}.tmp`; those of a kept name are kept:
/// a write may be running). Files kept aside (`.rec.rechazado`...) are
/// never deleted.
pub fn remove_stale(dir: &Path, keep: &[String]) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let owner = if name.ends_with(".rec") {
            Some(name.as_str())
        } else if name.ends_with(".tmp") {
            name.find(".rec.").map(|i| &name[..i + 4])
        } else {
            None
        };
        if let Some(owner) = owner {
            if !keep.iter().any(|k| k == owner) {
                let _ = fs::remove_file(e.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "myedit-session-{name}-{}-{}",
            std::process::id(),
            crate::insert::uuid_v4()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn content(d: &Document) -> Vec<u8> {
        d.bytes(0..d.byte_len()).into_owned()
    }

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

    #[test]
    fn session_file_round_trip_and_lenient() {
        let dir = tmpdir("json");
        let s = SessionFile {
            version: 1,
            clean_exit: true,
            active: 1,
            tabs: vec![
                TabState {
                    path: Some(dir.join("a.txt")),
                    caret: 10,
                    anchor: 4,
                    top_line: 3,
                    pinned: true,
                    ..Default::default()
                },
                TabState {
                    untitled: 2,
                    recovery: Some("x.rec".into()),
                    ..Default::default()
                },
            ],
        };
        s.save(&dir).unwrap();
        assert_eq!(SessionFile::load(&dir).unwrap(), s);
        fs::write(
            dir.join(SESSION_FILE),
            r#"{"tabs":[{"caret":5,"nuevo":1}],"x":2}"#,
        )
        .unwrap();
        let l = SessionFile::load(&dir).unwrap();
        assert_eq!(l.tabs[0].caret, 5);
        assert!(!l.clean_exit);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn untitled_text_round_trips() {
        let dir = tmpdir("untitled");
        let mut d = Document::new();
        d.insert(0, "texto sin guardar\r\nsegunda línea").unwrap();
        let job = RecoveryJob {
            tab: 0,
            version: 0,
            file: dir.join("u.rec"),
            header: header_for(&d, None, false),
            snapshot: d.snapshot(),
            base_is_file: false,
            seq: 1,
            gate: RecGate::default(),
        };
        job.run().unwrap();
        let (h, delta) = read_recovery(&dir.join("u.rec")).unwrap();
        assert_eq!(h.path, None);
        let mut back = Document::new();
        apply_recovery(&mut back, &h, &delta).unwrap();
        assert_eq!(content(&back), content(&d));
        assert!(back.is_dirty());
        fs::remove_dir_all(dir).ok();
    }

    /// A big file with a few edits: the recovery file holds only the delta
    /// (never a copy of the file) and restores the edits exactly; once the
    /// file changes on disk the delta is refused.
    #[test]
    fn huge_file_delta_only_recovery() {
        let dir = tmpdir("huge");
        let path = dir.join("grande.log");
        let line = "2026-11-30 12:00:00 INFO linea de registro con algo de texto\n";
        let n_lines = (48usize << 20) / line.len();
        {
            let mut f = io::BufWriter::new(File::create(&path).unwrap());
            for i in 0..n_lines {
                write!(f, "{i:08} {line}").unwrap();
            }
        }
        let size = fs::metadata(&path).unwrap().len();
        assert!(size > 40 << 20);
        let mut doc = Document::open(&path).unwrap();
        wait_ready(&mut doc);
        doc.insert(0, "CABECERA NUEVA\n").unwrap();
        let mid = doc.offset_of_line(n_lines as u64 / 2).unwrap();
        doc.delete(mid..mid + 100).unwrap();
        doc.insert(mid, "«editado en medio»").unwrap();
        let end = doc.byte_len();
        doc.insert(end, "cola añadida\n").unwrap();
        doc.set_line_ending(LineEnding::Lf);
        assert!(doc.delta_base_is_file());
        let rec = dir.join("t.rec");
        RecoveryJob {
            tab: 0,
            version: 0,
            file: rec.clone(),
            header: header_for(&doc, None, true),
            snapshot: doc.snapshot(),
            base_is_file: true,
            seq: 1,
            gate: RecGate::default(),
        }
        .run()
        .unwrap();
        let rec_size = fs::metadata(&rec).unwrap().len();
        assert!(rec_size < 4096, "recovery file is {rec_size} bytes");

        // Restart: reopen the file and reapply.
        let (h, delta) = read_recovery(&rec).unwrap();
        assert!(h.fingerprint.is_some());
        let mut back = Document::open(&path).unwrap();
        wait_ready(&mut back);
        apply_recovery(&mut back, &h, &delta).unwrap();
        assert_eq!(back.byte_len(), doc.byte_len());
        assert!(content(&back) == content(&doc), "recovered content differs");
        assert_eq!(back.line_ending(), LineEnding::Lf);
        back.undo();
        assert_eq!(back.byte_len(), size, "undo goes back to the file");
        drop(back);

        // The file changes (same size, one byte in the middle): refused.
        drop(doc);
        {
            let mut f = fs::OpenOptions::new().write(true).open(&path).unwrap();
            f.seek(SeekFrom::Start(size / 2)).unwrap();
            f.write_all(b"#").unwrap();
        }
        let mut changed = Document::open(&path).unwrap();
        wait_ready(&mut changed);
        let before = content(&changed);
        assert_eq!(
            apply_recovery(&mut changed, &h, &delta),
            Err(RecoverError::SourceChanged)
        );
        assert!(content(&changed) == before, "nothing applied");
        assert!(!changed.is_dirty());
        drop(changed);
        // A truncated file is refused too.
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(size - 10)
            .unwrap();
        assert_eq!(check_source(&h), Err(RecoverError::SourceChanged));
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn damaged_recovery_files_are_rejected() {
        let dir = tmpdir("bad");
        let p = dir.join("b.rec");
        fs::write(&p, b"no").unwrap();
        assert!(read_recovery(&p).is_err());
        let d = EditDelta::from_text(b"hola");
        write_recovery(&p, &RecoveryHeader::default(), &d).unwrap();
        let mut bytes = fs::read(&p).unwrap();
        bytes.truncate(bytes.len() - 2);
        fs::write(&p, bytes).unwrap();
        assert!(read_recovery(&p).is_err());
        remove_stale(&dir, &[]);
        assert!(!p.exists());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn fingerprint_sees_size_and_content() {
        let dir = tmpdir("fp");
        let p = dir.join("f.bin");
        fs::write(&p, vec![7u8; 100_000]).unwrap();
        let a = Fingerprint::of(&p).unwrap();
        assert_eq!(a, Fingerprint::of(&p).unwrap());
        let mut v = vec![7u8; 100_000];
        v[0] = 8;
        fs::write(&p, &v).unwrap();
        let b = Fingerprint::of(&p).unwrap();
        assert_ne!(a.sample_hash, b.sample_hash);
        fs::remove_dir_all(dir).ok();
    }

    /// The delta's fingerprint must describe the file the document read
    /// (its recorded stamp), not whatever is on disk when the recovery is
    /// written: once the file was replaced the header has none and the job
    /// stores the full text, which restores the edits over any file.
    #[test]
    fn fingerprint_comes_from_the_documents_own_file() {
        let dir = tmpdir("stamp");
        let path = dir.join("a.txt");
        fs::write(
            &path, "abc
",
        )
        .unwrap();
        let mut doc = Document::open(&path).unwrap();
        wait_ready(&mut doc);
        doc.insert(0, "X").unwrap();
        let h = header_for(&doc, None, true);
        let fp = h.fingerprint.expect("fingerprint of the file read");
        assert!(fp.matches_stamp(doc.file_stamp()));
        assert!(!fp.matches_stamp(None));
        // Replaced between the base check and the fingerprint read.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let tmp = dir.join("a.new");
        fs::write(
            &tmp,
            "otro contenido distinto
",
        )
        .unwrap();
        if fs::rename(&tmp, &path).is_err() {
            fs::remove_file(&path).unwrap();
            fs::rename(&tmp, &path).unwrap();
        }
        let h = header_for(&doc, None, true);
        assert_eq!(h.fingerprint, None, "fingerprint of another file");
        let rec = dir.join("s.rec");
        RecoveryJob {
            tab: 0,
            version: 0,
            file: rec.clone(),
            header: h,
            snapshot: doc.snapshot(),
            base_is_file: true,
            seq: 1,
            gate: RecGate::default(),
        }
        .run()
        .unwrap();
        let (h, delta) = read_recovery(&rec).unwrap();
        assert!(h.is_full_text());
        let mut back = Document::open(&path).unwrap();
        wait_ready(&mut back);
        apply_recovery(&mut back, &h, &delta).unwrap();
        assert_eq!(
            content(&back),
            b"Xabc
"
        );
        drop((doc, back));
        fs::remove_dir_all(dir).ok();
    }

    /// Temporary recovery files go with their recovery file; files kept
    /// aside are never deleted.
    #[test]
    fn remove_stale_handles_numbered_temp_files() {
        let dir = tmpdir("stale");
        for n in [
            "a.rec",
            "a.rec.7.tmp",
            "a.rec.tmp",
            "b.rec",
            "b.rec.3.tmp",
            "b.rec.rechazado",
            "c.rec.pendiente",
            "otro.tmp",
        ] {
            fs::write(dir.join(n), b"x").unwrap();
        }
        remove_stale(&dir, &["a.rec".to_string()]);
        let mut left: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "a.rec",
                "a.rec.7.tmp",
                "a.rec.tmp",
                "b.rec.rechazado",
                "c.rec.pendiente",
                "otro.tmp"
            ]
        );
        fs::remove_dir_all(dir).ok();
    }
}
