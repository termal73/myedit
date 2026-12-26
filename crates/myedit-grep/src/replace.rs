//! Replace in files: applies a replacement to the files found by a search.
//!
//! Every file goes through the editor's own machinery: it is opened as a
//! [`Document`] (encoding, BOM and line endings detected), replaced with
//! [`Document::replace_all`] (same matcher semantics, `$1` expansion in regex
//! mode) and written with [`Document::save_blocking`] (temp file + fsync +
//! atomic rename, attributes preserved, refuses on external changes).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime};

use myedit_core::encoding_rs;
use myedit_core::{Document, Encoding, LoadState, Matcher, OpenOptions, ReadMode, SaveConflict};

use crate::{FileResult, SearchQuery};

/// A file chosen for replacing, with what the search saw of it.
#[derive(Clone, Debug)]
pub struct ReplaceFile {
    pub path: PathBuf,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub count: u64,
}

impl From<&FileResult> for ReplaceFile {
    fn from(f: &FileResult) -> ReplaceFile {
        ReplaceFile {
            path: f.path.clone(),
            size: f.size,
            modified: f.modified,
            count: f.count,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ReplaceOptions {
    /// Only files inside this folder are ever touched.
    pub root: PathBuf,
    pub query: SearchQuery,
    pub replacement: String,
    pub files: Vec<ReplaceFile>,
    /// Keep a copy of every changed file as `name.ext.bak` (`.bak1`, ...).
    pub backup: bool,
    pub read_mode: ReadMode,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplaceOutcome {
    Replaced {
        count: u64,
        backup: Option<PathBuf>,
    },
    /// The file no longer has matches (nothing written).
    Unchanged,
    /// Not written; the reason (Spanish).
    Failed(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplaceSummary {
    pub files_replaced: u64,
    pub replacements: u64,
    pub files_failed: u64,
    pub files_unchanged: u64,
    pub cancelled: bool,
}

pub enum ReplaceEvent {
    File {
        path: PathBuf,
        outcome: ReplaceOutcome,
    },
    /// Always the last event.
    Done(ReplaceSummary),
}

/// A running replace. Dropping it cancels the files not yet started (the one
/// in progress finishes: a file is never left half written).
pub struct GrepReplace {
    rx: Receiver<ReplaceEvent>,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl GrepReplace {
    pub fn start(opts: ReplaceOptions) -> Result<GrepReplace, String> {
        let matcher = opts
            .query
            .compile()
            .map_err(|e| format!("Búsqueda no válida: {e}"))?;
        let root = fs::canonicalize(&opts.root)
            .map_err(|e| format!("No se puede abrir la carpeta: {e}"))?;
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let c = Arc::clone(&cancel);
        let handle = thread::Builder::new()
            .name("myedit-grep-replace".into())
            .spawn(move || {
                let mut sum = ReplaceSummary::default();
                for f in &opts.files {
                    if c.load(Ordering::Relaxed) {
                        sum.cancelled = true;
                        break;
                    }
                    let outcome = replace_file(&root, f, &matcher, &opts);
                    match &outcome {
                        ReplaceOutcome::Replaced { count, .. } => {
                            sum.files_replaced += 1;
                            sum.replacements += count;
                        }
                        ReplaceOutcome::Unchanged => sum.files_unchanged += 1,
                        ReplaceOutcome::Failed(_) => sum.files_failed += 1,
                    }
                    let _ = tx.send(ReplaceEvent::File {
                        path: f.path.clone(),
                        outcome,
                    });
                }
                let _ = tx.send(ReplaceEvent::Done(sum));
            })
            .map_err(|e| e.to_string())?;
        Ok(GrepReplace {
            rx,
            cancel,
            handle: Some(handle),
        })
    }

    pub fn events(&self) -> &Receiver<ReplaceEvent> {
        &self.rx
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Waits for the end: per-file outcomes and the summary.
    pub fn collect(self) -> (Vec<(PathBuf, ReplaceOutcome)>, ReplaceSummary) {
        let mut files = Vec::new();
        let mut sum = ReplaceSummary::default();
        while let Ok(ev) = self.rx.recv() {
            match ev {
                ReplaceEvent::File { path, outcome } => files.push((path, outcome)),
                ReplaceEvent::Done(s) => {
                    sum = s;
                    break;
                }
            }
        }
        (files, sum)
    }
}

impl Drop for GrepReplace {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn fail(s: impl Into<String>) -> ReplaceOutcome {
    ReplaceOutcome::Failed(s.into())
}

fn unchanged_since_scan(path: &Path, f: &ReplaceFile) -> Result<(), String> {
    let md = fs::symlink_metadata(path).map_err(|e| format!("No se puede leer el archivo: {e}"))?;
    if md.file_type().is_symlink() {
        return Err("Enlace simbólico: no se modifica".into());
    }
    if !md.is_file() {
        return Err("Ya no es un archivo normal".into());
    }
    if md.len() != f.size || md.modified().ok() != f.modified {
        return Err("El archivo ha cambiado desde la búsqueda: vuelve a buscar".into());
    }
    Ok(())
}

/// Whether `text` can be written in `enc` without losing characters.
fn encodable(enc: Encoding, text: &str) -> bool {
    match enc {
        Encoding::Utf8 | Encoding::Utf16Le | Encoding::Utf16Be | Encoding::Utf7 => true,
        Encoding::Windows1252 => !encoding_rs::WINDOWS_1252.encode(text).2,
        Encoding::Other(e) => !e.encode(text).2,
    }
}

/// Whether the file decodes from `enc` without malformed sequences. UTF-8
/// documents are edited as raw bytes (invalid bytes survive), so only
/// transcoded encodings can lose data.
fn decodes_cleanly(path: &Path, enc: Encoding) -> io::Result<bool> {
    use std::io::Read;
    let rs = match enc {
        Encoding::Utf8 => return Ok(true),
        // Detection never picks UTF-7: a tab forced to it is left alone.
        Encoding::Utf7 => return Ok(false),
        Encoding::Utf16Le => encoding_rs::UTF_16LE,
        Encoding::Utf16Be => encoding_rs::UTF_16BE,
        Encoding::Windows1252 => encoding_rs::WINDOWS_1252,
        Encoding::Other(e) => e,
    };
    // BOM handling as on open: a BOM of `enc` is skipped, not decoded.
    let mut dec = rs.new_decoder_with_bom_removal();
    let mut file = fs::File::open(path)?;
    let mut inp = vec![0u8; 1 << 20];
    let mut out = vec![0u8; 64 << 10];
    loop {
        let n = file.read(&mut inp)?;
        let last = n == 0;
        let mut input = &inp[..n];
        loop {
            let (res, read, _) = dec.decode_to_utf8_without_replacement(input, &mut out, last);
            input = &input[read..];
            match res {
                encoding_rs::DecoderResult::InputEmpty => break,
                encoding_rs::DecoderResult::OutputFull => {}
                encoding_rs::DecoderResult::Malformed(..) => return Ok(false),
            }
        }
        if last {
            return Ok(true);
        }
    }
}

/// Copies `path` to the first free `.bak`, `.bak1`... The name is taken
/// with an exclusive create, which never follows a link: a planted
/// `x.bak -> elsewhere` (even a dangling one) is skipped, not written.
fn make_backup(path: &Path) -> std::io::Result<PathBuf> {
    let base = path.as_os_str().to_os_string();
    for i in 0u32.. {
        let mut n = base.clone();
        n.push(if i == 0 {
            ".bak".to_string()
        } else {
            format!(".bak{i}")
        });
        let p = PathBuf::from(n);
        match fs::OpenOptions::new().write(true).create_new(true).open(&p) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
        return match fs::copy(path, &p) {
            Ok(_) => Ok(p),
            Err(e) => {
                let _ = fs::remove_file(&p);
                Err(e)
            }
        };
    }
    unreachable!()
}

fn replace_file(
    root: &Path,
    f: &ReplaceFile,
    m: &Matcher,
    opts: &ReplaceOptions,
) -> ReplaceOutcome {
    // A symlink is never written through (reported as such, not as a
    // file outside the folder).
    if fs::symlink_metadata(&f.path).is_ok_and(|m| m.file_type().is_symlink()) {
        return fail("Enlace simbólico: no se modifica");
    }
    // Never leave the chosen folder (symlinks, `..`, stale entries).
    match fs::canonicalize(&f.path) {
        Ok(c) if c.starts_with(root) => {}
        Ok(_) => return fail("El archivo está fuera de la carpeta elegida"),
        Err(e) => return fail(format!("No se puede acceder al archivo: {e}")),
    }
    if let Err(e) = unchanged_since_scan(&f.path, f) {
        return fail(e);
    }
    let o = OpenOptions {
        read_mode: opts.read_mode,
        ..Default::default()
    };
    let mut doc = match Document::open_with(&f.path, &o) {
        Ok(d) => d,
        Err(e) => return fail(format!("No se puede abrir: {e}")),
    };
    loop {
        doc.poll();
        match doc.load_state() {
            LoadState::Copying { .. } | LoadState::Transcoding { .. } => {
                thread::sleep(Duration::from_millis(5))
            }
            LoadState::Failed(e) => return fail(format!("No se puede abrir: {e}")),
            _ => break,
        }
    }
    // Checked again now that the file is open: it is what we will replace.
    if let Err(e) = unchanged_since_scan(&f.path, f) {
        return fail(e);
    }
    // A file whose bytes did not decode cleanly was opened with U+FFFD in
    // place of the bad bytes: saving it would lose them.
    match decodes_cleanly(&f.path, doc.encoding()) {
        Ok(true) => {}
        Ok(false) => {
            return fail(format!(
                "Codificación con errores ({}): no se modifica para no perder bytes",
                doc.encoding().name()
            ))
        }
        Err(e) => return fail(format!("No se puede leer el archivo: {e}")),
    }
    if !encodable(doc.encoding(), &opts.replacement) {
        return fail(format!(
            "El texto de reemplazo tiene caracteres que no existen en {}",
            doc.encoding().name()
        ));
    }
    let count = match doc.replace_all(m, &opts.replacement) {
        Ok(0) => return ReplaceOutcome::Unchanged,
        Ok(n) => n,
        Err(e) => return fail(format!("No se pudo reemplazar: {e:?}")),
    };
    let backup = if opts.backup {
        match make_backup(&f.path) {
            Ok(b) => Some(b),
            Err(e) => return fail(format!("No se pudo crear la copia de seguridad: {e}")),
        }
    } else {
        None
    };
    match doc.save_blocking() {
        Ok(_) => ReplaceOutcome::Replaced { count, backup },
        Err(e) => {
            if let Some(b) = &backup {
                let _ = fs::remove_file(b);
            }
            fail(save_error(&e))
        }
    }
}

fn save_error(e: &io::Error) -> String {
    match SaveConflict::of(e) {
        Some(c) => format!("No se ha guardado: {c}"),
        None => format!("No se pudo guardar: {e}"),
    }
}
