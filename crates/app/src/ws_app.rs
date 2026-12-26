//! File, session and app-level features (child module of `app`): sessions
//! and hot exit, crash recovery, single instance, recently closed tabs,
//! clipboard history, close / save variants, line ending and encoding
//! changes, backups, open warnings, external tools...
//!
//! Commands are registered in `ws_commands.rs`; dialogs, the tab bar and
//! the status bar segments are drawn in `ws_ui.rs`.

use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use eframe::egui::{Context, Event, OutputCommand, ViewportCommand};
use myedit_core::{EditDelta, Encoding, LineEnding, LoadState, ReplacePlan};

use super::ws_ui::WsDialog;
use super::{Dialog, MyEditApp, Tab};
use crate::clip_history::ClipHistory;
use crate::format;
use crate::instance::{Endpoint, Launch, Server};
use crate::session::{
    self, apply_recovery, encoding_by_name, eol_from_str, header_for, read_recovery, Fingerprint,
    RecGate, RecoveryHeader, RecoveryJob, Saver, SessionFile, TabState, MAX_FULL_TEXT,
};
use crate::ws_settings::{BackupMode, ExternalTool, MAX_CLOSED};

pub(super) const LOCK_READ_ONLY: &str =
    "Documento de solo lectura (Archivo › Solo lectura o la barra de estado para editarlo)";

/// For this long after start, a window that is not the session owner
/// retries to become it.
const PRIMARY_RETRY_SECS: f64 = 8.0;

/// Binary documents are saved byte for byte (L1).
pub(super) const BINARY_NO_CONVERT: &str = "El documento está abierto como binario y se guarda byte a byte: vuelve a abrirlo como texto para cambiar la codificación, el BOM o los fines de línea";

/// Largest file inserted by "Insertar archivo".
pub(super) const MAX_INSERT_FILE: u64 = 64 << 20;
/// Largest file copied by a backup before saving.
pub(super) const MAX_BACKUP: u64 = 256 << 20;
/// Documents up to this size convert line endings in the UI thread.
const EOL_INLINE: u64 = 8 << 20;

/// Per-tab state of these features.
pub(super) struct TabWs {
    /// Name of the file type whose open-time defaults were applied
    /// (config_ui.rs).
    pub file_type: Option<String>,
    /// Stable id of the tab in the session (recovery file name).
    pub uid: String,
    pub pinned: bool,
    /// Read-only by the user ("Solo lectura", `-r`).
    pub read_only: bool,
    /// Highlighting language id chosen in the status bar or Ver ›
    /// Resaltado (`None`: from the extension); drives every pane's
    /// highlighter and is kept by sessions.
    pub language: Option<String>,
    /// Encoding the file was explicitly read with.
    pub read_encoding: Option<Encoding>,
    /// Unsaved changes recovered from the last session, applied once the
    /// document has loaded.
    pub pending: Option<(RecoveryHeader, EditDelta)>,
    /// Caret / anchor / top line to restore once the document has loaded.
    pub view: Option<(u64, u64, u64)>,
    /// Bookmarks, folds, split and hex view to restore once the document
    /// has loaded (and its recovered changes are applied).
    pub restore: Option<ViewRestore>,
    /// Position (1-based line, column) requested on the command line.
    pub goto: Option<(u64, Option<u64>)>,
    /// Document version whose recovery file is on disk.
    pub written: Option<u64>,
    /// The recovery file on disk (`written`) is a delta against the file
    /// with this fingerprint (`None`: full text, staged copy or nothing).
    /// Once the file on disk is no longer that base, the delta is useless:
    /// it is rewritten as full text (or the tab stops being recoverable).
    pub written_base: Option<Fingerprint>,
    /// The file changed on disk under a delta recovery: rewrite it at the
    /// next frame instead of waiting for the autosave timer.
    pub rec_urgent: bool,
    /// Serializes every writer of this tab's recovery file (background
    /// saver, exit save, in-place save hook) and drops out-of-order writes;
    /// see [`session::write_recovery_ordered`].
    pub rec_gate: RecGate,
    /// Last write number allocated (UI thread) for this tab's recovery file.
    pub rec_seq: u64,
    /// Document version whose recovery file could not be written at exit:
    /// that version is not recoverable (closing asks to save it).
    pub rec_failed: Option<u64>,
    /// A background recovery write failed (reported once).
    pub rec_error_reported: bool,
    /// Set (by the document's staged save hook) when an in-place save
    /// recorded its staged copy as this tab's recovery file.
    pub staged_flag: Arc<AtomicBool>,
    /// The tab's recovery file is that staged copy (while the in-place
    /// save runs).
    pub staged_rec: bool,
    /// File stamp of the last failed reload ("Recargar" / automatic): no
    /// automatic reload again until the file changes.
    pub reload_failed: Option<Option<(u64, std::time::SystemTime)>>,
    pub save_started: Option<Instant>,
    pub load_started: Instant,
    pub load_reported: bool,
    /// Open warnings (NUL bytes...) not checked yet.
    pub warn_pending: bool,
}

impl TabWs {
    /// Number of the next write of this tab's recovery file (increasing).
    pub fn next_rec_seq(&mut self) -> u64 {
        self.rec_seq += 1;
        self.rec_seq
    }
}

impl Default for TabWs {
    fn default() -> Self {
        TabWs {
            uid: crate::insert::uuid_v4()[..13].replace('-', ""),
            pinned: false,
            read_only: false,
            language: None,
            read_encoding: None,
            pending: None,
            view: None,
            restore: None,
            goto: None,
            written: None,
            written_base: None,
            rec_urgent: false,
            rec_gate: RecGate::default(),
            rec_seq: 0,
            rec_failed: None,
            rec_error_reported: false,
            staged_flag: Arc::new(AtomicBool::new(false)),
            staged_rec: false,
            reload_failed: None,
            save_started: None,
            load_started: Instant::now(),
            load_reported: false,
            warn_pending: false,
            file_type: None,
        }
    }
}

/// Session state of a tab beyond its caret: bookmarks, folds, split
/// window and hex view.
#[derive(Clone, Debug, Default)]
pub(super) struct ViewRestore {
    pub bookmarks: Vec<crate::bookmarks::SavedBookmark>,
    pub folds: Vec<(u64, u64)>,
    pub split: Option<session::SplitState>,
    pub hex: Option<u64>,
}

impl ViewRestore {
    fn is_empty(&self) -> bool {
        self.bookmarks.is_empty()
            && self.folds.is_empty()
            && self.split.is_none()
            && self.hex.is_none()
    }
}

/// The folded regions of an editor.
fn folds_of(ed: &crate::editor::Editor) -> Vec<(u64, u64)> {
    ed.lines.folded_in(0..u64::MAX).collect()
}

/// Folds `folds` in `ed` (clamped to the document).
fn restore_folds(
    ed: &mut crate::editor::Editor,
    doc: &myedit_core::Document,
    folds: &[(u64, u64)],
) {
    let last = doc.line_count().known.saturating_sub(1);
    for &(h, e) in folds {
        if h < last {
            ed.lines.fold(h, e.min(last));
        }
    }
}

/// A closed tab, for "Reabrir pestaña cerrada".
#[derive(Clone, Debug)]
pub(super) struct ClosedTab {
    pub path: PathBuf,
    pub caret: u64,
    pub top_line: u64,
}

/// How the next clipboard paste is transformed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PasteMode {
    /// Each line prefixed with "> ".
    Quoted,
    /// Line breaks replaced by spaces.
    SingleLine,
    /// In a new tab ("Nuevo y pegar").
    NewTab,
    /// In a new tab, quoted ("Nuevo y pegar como cita", panels.rs).
    NewQuoted,
    /// In a new Markdown tab, HTML converted (panels.rs).
    NewMarkdown,
    /// In a new HTML tab, Markdown converted (panels.rs).
    NewHtml,
    /// Through the system's ANSI code page (nav_commands.rs).
    SystemEncoding,
}

/// A background whole-document job (line ending conversion).
pub(super) struct EolJob {
    pub tab: u64,
    pub target: LineEnding,
    pub cancel: Arc<AtomicBool>,
    pub progress: Arc<AtomicU64>,
    pub total: u64,
    pub handle: std::thread::JoinHandle<Option<ReplacePlan>>,
}

/// "Verificar con el archivo en disco" running in the background.
pub(super) struct VerifyJob {
    pub name: String,
    pub handle: std::thread::JoinHandle<Result<(String, String), String>>,
}

pub(super) struct WsState {
    pub endpoint: Endpoint,
    pub server: Option<Server>,
    /// This window owns the session (it listens on the endpoint).
    pub primary: bool,
    pub next_primary_try: f64,
    pub saver: Saver,
    pub next_autosave: f64,
    pub next_file_autosave: f64,
    /// The session file / recovery files must be refreshed.
    pub session_dirty: bool,
    /// The session file must be written now (a save changed which
    /// recovery files it references).
    pub session_now: bool,
    pub closed: Vec<ClosedTab>,
    pub clip: ClipHistory,
    /// Transformation of the next paste and when it was asked for.
    pub paste_mode: Option<(PasteMode, f64)>,
    pub auto_copy_last: Option<(u64, Range<u64>)>,
    /// Tabs waiting to be closed / saved one after another (ids).
    pub close_queue: Vec<u64>,
    pub save_queue: Vec<u64>,
    pub eol_job: Option<EolJob>,
    pub verify: Option<VerifyJob>,
    /// Last command run other than the repeat commands.
    pub repeatable: Option<&'static str>,
    /// Tab being dragged in the tab bar (index) and the tab rects.
    pub drag_tab: Option<usize>,
    pub tab_rects: Vec<eframe::egui::Rect>,
    /// The previous run did not end cleanly (recovered after a crash).
    pub crashed: bool,
    /// The final session save was done ([`MyEditApp::ws_on_exit`]).
    pub exit_saved: bool,
    /// Recovery files (`{uid}.rec` names) that could not be applied nor set
    /// aside: never deleted by the session cleanup while this runs.
    pub kept_recs: Vec<String>,
}

impl WsState {
    pub fn new(endpoint: Endpoint, clip_entries: usize) -> WsState {
        WsState {
            endpoint,
            server: None,
            primary: false,
            next_primary_try: 0.0,
            saver: Saver::default(),
            next_autosave: 0.0,
            next_file_autosave: 0.0,
            session_dirty: false,
            session_now: false,
            closed: Vec::new(),
            clip: ClipHistory::new(clip_entries),
            paste_mode: None,
            auto_copy_last: None,
            close_queue: Vec::new(),
            save_queue: Vec::new(),
            eol_job: None,
            verify: None,
            repeatable: None,
            drag_tab: None,
            tab_rects: Vec::new(),
            crashed: false,
            exit_saved: false,
            kept_recs: Vec::new(),
        }
    }
}

/// Encodings offered when nothing is configured.
pub(super) fn default_encodings() -> Vec<Encoding> {
    use myedit_core::encoding_rs as e;
    let mut v = super::save_encodings();
    for x in [
        e::ISO_8859_2,
        e::WINDOWS_1253,
        e::WINDOWS_1254,
        e::KOI8_R,
        e::EUC_JP,
        e::ISO_2022_JP,
        e::GB18030,
    ] {
        v.push(Encoding::from_encoding_rs(x));
    }
    v
}

/// Every encoding the preferences can enable.
pub(super) fn all_encodings() -> Vec<Encoding> {
    use myedit_core::encoding_rs as e;
    let mut v = default_encodings();
    for x in [
        e::IBM866,
        e::ISO_8859_3,
        e::ISO_8859_4,
        e::ISO_8859_5,
        e::ISO_8859_6,
        e::ISO_8859_7,
        e::ISO_8859_8,
        e::ISO_8859_10,
        e::ISO_8859_13,
        e::ISO_8859_14,
        e::ISO_8859_16,
        e::KOI8_U,
        e::MACINTOSH,
        e::WINDOWS_874,
        e::WINDOWS_1255,
        e::WINDOWS_1256,
        e::WINDOWS_1257,
        e::WINDOWS_1258,
        e::X_MAC_CYRILLIC,
    ] {
        v.push(Encoding::from_encoding_rs(x));
    }
    v
}

/// Whether two paths name the same existing file.
pub(super) fn same_file(a: &Path, b: &Path) -> bool {
    matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
}

/// Renames `from` to `to` without ever replacing an existing `to`, even
/// one created after any check (atomic no-replace rename; a change of case
/// only on a case-insensitive volume is allowed).
pub(super) fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
        let w = |p: &Path| -> Vec<u16> { p.as_os_str().encode_wide().chain([0]).collect() };
        let (f, t) = (w(from), w(to));
        // SAFETY: NUL-terminated wide strings; flags 0 = never replace.
        if unsafe { MoveFileExW(f.as_ptr(), t.as_ptr(), 0) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = |p: &Path| {
            std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(std::io::Error::other)
        };
        let (f, t) = (c(from)?, c(to)?);
        // SAFETY: NUL-terminated paths relative to the current directory.
        let r = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                f.as_ptr(),
                libc::AT_FDCWD,
                t.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if r == 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EINVAL) | Some(libc::ENOSYS) | Some(libc::ENOTSUP) => {
                link_then_unlink(from, to)
            }
            _ => Err(e),
        }
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        link_then_unlink(from, to)
    }
}

/// No-replace rename where the filesystem has no such rename: a new hard
/// link (which fails if `to` exists), then the old name goes.
#[cfg(unix)]
fn link_then_unlink(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::hard_link(from, to)?;
    fs::remove_file(from)
}

/// Problems worth a warning in the first bytes of a file.
pub(super) fn open_warnings(sample: &[u8], complete: bool) -> Vec<&'static str> {
    let mut w = Vec::new();
    if memchr::memchr(0, sample).is_some() {
        w.push("contiene bytes NUL (¿archivo binario?)");
    }
    match std::str::from_utf8(sample) {
        Ok(_) => {}
        // A character cut by the end of the sample is not an error.
        Err(e) if !complete && e.error_len().is_none() => {}
        Err(_) => w.push("contiene bytes que no son UTF-8 válido"),
    }
    let (mut lf, mut crlf, mut cr) = (0u32, 0u32, 0u32);
    for i in memchr::memchr2_iter(b'\r', b'\n', sample) {
        if sample[i] == b'\n' {
            if i > 0 && sample[i - 1] == b'\r' {
                crlf += 1;
            } else {
                lf += 1;
            }
        } else if i + 1 < sample.len() && sample[i + 1] != b'\n' {
            cr += 1;
        }
    }
    if [lf, crlf, cr].iter().filter(|&&n| n > 0).count() > 1 {
        w.push("mezcla finales de línea distintos (CRLF, LF, CR)");
    }
    w
}

/// Splits an argument string into words: spaces separate, double quotes
/// group.
pub(super) fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut any = false;
    for c in s.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            c => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Values of the `$(...)` variables of external tools.
pub(super) struct ToolVars {
    pub path: String,
    pub dir: String,
    pub file_name: String,
    pub sel_text: String,
    pub line: u64,
    pub col: u64,
}

pub(super) fn expand_vars(s: &str, v: &ToolVars) -> String {
    s.replace("$(Path)", &v.path)
        .replace("$(Dir)", &v.dir)
        .replace("$(FileName)", &v.file_name)
        .replace("$(SelText)", &v.sel_text)
        .replace("$(Line)", &v.line.to_string())
        .replace("$(Col)", &v.col.to_string())
}

/// Backup name for `target` taken at `stamp` (`AAAA-MM-DDTHHMMSS`).
pub(super) fn backup_path(
    target: &Path,
    mode: BackupMode,
    dir: Option<&Path>,
    stamp: &str,
) -> Option<PathBuf> {
    let name = target.file_name()?.to_string_lossy().into_owned();
    match mode {
        BackupMode::Off => None,
        BackupMode::SameFolder => Some(target.with_file_name(format!("{name}.bak"))),
        BackupMode::Folder => Some(dir?.join(format!("{name}.{stamp}.bak"))),
    }
}

/// Opens the folder containing `path` in the file manager, selecting it.
pub(super) fn reveal_in_file_manager(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("explorer")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn()
            .map(|_| ())
    }
    #[cfg(not(windows))]
    {
        let dir = path.parent().unwrap_or(path);
        std::process::Command::new("xdg-open")
            .arg(dir)
            .spawn()
            .map(|_| ())
    }
}

/// Opens a terminal in `dir`.
pub(super) fn open_terminal(dir: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        // Full path: `start` looks for a bare "cmd" in `dir` first.
        let cmd = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd".into());
        std::process::Command::new(&cmd)
            .args(["/C", "start", ""])
            .arg(&cmd)
            .arg("/K")
            .current_dir(dir)
            .spawn()
            .map(|_| ())
    }
    #[cfg(not(windows))]
    {
        let mut last = std::io::Error::other("no se ha encontrado ningún terminal");
        for t in [
            "x-terminal-emulator",
            "gnome-terminal",
            "konsole",
            "xfce4-terminal",
            "xterm",
        ] {
            match std::process::Command::new(t).current_dir(dir).spawn() {
                Ok(_) => return Ok(()),
                Err(e) => last = e,
            }
        }
        Err(last)
    }
}

/// SHA-256 of `snapshot` encoded as it would be saved.
fn content_sha256(snap: &myedit_core::Snapshot, enc: Encoding, bom: bool) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    if bom {
        h.update(enc.bom());
    }
    let len = snap.len();
    let mut carry: Vec<u8> = Vec::new();
    let mut encoder = match enc {
        Encoding::Utf8 | Encoding::Utf16Le | Encoding::Utf16Be | Encoding::Utf7 => None,
        Encoding::Windows1252 => Some(myedit_core::encoding_rs::WINDOWS_1252.new_encoder()),
        Encoding::Other(e) => Some(e.new_encoder()),
    };
    let mut utf7 = myedit_core::utf7::Utf7Encoder::new();
    let mut out = vec![0u8; 1 << 16];
    let mut feed = |text: &str, last: bool, h: &mut Sha256| match enc {
        Encoding::Utf16Le => {
            for u in text.encode_utf16() {
                h.update(u.to_le_bytes());
            }
        }
        Encoding::Utf16Be => {
            for u in text.encode_utf16() {
                h.update(u.to_be_bytes());
            }
        }
        Encoding::Utf7 => {
            let mut b = Vec::new();
            utf7.push_str(text, &mut b);
            if last {
                utf7.finish(&mut b);
            }
            h.update(&b);
        }
        _ => {
            let Some(e) = encoder.as_mut() else { return };
            let mut src = text;
            loop {
                let (res, read, written, _) = e.encode_from_utf8(src, &mut out, last);
                // Unmappable characters are written as "?" on save.
                h.update(&out[..written]);
                src = &src[read..];
                if matches!(res, myedit_core::encoding_rs::CoderResult::InputEmpty) {
                    break;
                }
            }
        }
    };
    for chunk in snap.chunks(0..len) {
        if matches!(enc, Encoding::Utf8) {
            h.update(chunk);
            continue;
        }
        carry.extend_from_slice(chunk);
        let valid = match std::str::from_utf8(&carry) {
            Ok(_) => carry.len(),
            Err(e) => e.valid_up_to(),
        };
        let text = String::from_utf8_lossy(&carry[..valid]).into_owned();
        feed(&text, false, &mut h);
        carry.drain(..valid);
        if carry.len() > 4 {
            let t = String::from_utf8_lossy(&carry).into_owned();
            feed(&t, false, &mut h);
            carry.clear();
        }
    }
    let t = String::from_utf8_lossy(&carry).into_owned();
    feed(&t, true, &mut h);
    format!("{:x}", h.finalize())
}

fn file_sha256(path: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f = fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(format!("{:x}", h.finalize()))
}

impl MyEditApp {
    // ------------------------------------------------------------------
    // Startup
    // ------------------------------------------------------------------

    /// Starts listening for other launches, restores the last session and
    /// opens the files of this launch.
    pub(super) fn ws_startup(&mut self, ctx: &Context, launch: Launch) {
        if self.try_become_primary(ctx) {
            self.restore_session();
        }
        self.open_launch(launch);
        if self.tabs.is_empty() {
            self.new_tab();
        }
        self.ws.session_dirty = true;
    }

    /// Listens on the endpoint: this window then owns the session.
    fn try_become_primary(&mut self, ctx: &Context) -> bool {
        let c = ctx.clone();
        if let Ok(s) = Server::start(&self.ws.endpoint, Box::new(move || c.request_repaint())) {
            self.ws.server = Some(s);
            self.ws.primary = true;
        }
        self.ws.primary
    }

    /// While closing, other launches open their own window.
    pub(super) fn ws_set_closing(&self, closing: bool) {
        if let Some(s) = &self.ws.server {
            s.set_closing(closing);
        }
    }

    /// Opens the files other launches forwarded (accepted before this
    /// window started closing). Since they were promised to this window,
    /// a quit in progress is cancelled rather than losing them. True if
    /// there were any.
    pub(super) fn ws_take_forwarded(&mut self) -> bool {
        let mut got = Vec::new();
        if let Some(s) = &self.ws.server {
            while let Some(l) = s.try_recv() {
                got.push(l);
            }
        }
        if got.is_empty() {
            return false;
        }
        for l in got {
            self.open_launch(l);
        }
        self.ws.session_dirty = true;
        if self.exiting {
            self.exiting = false;
            self.pending_apply = None;
            self.ws.exit_saved = false;
            self.ws_set_closing(false);
            self.set_message("Cierre cancelado: se han recibido archivos de otra ejecución");
        }
        true
    }

    /// Opens the files of a launch (command line or forwarded).
    pub(super) fn open_launch(&mut self, l: Launch) {
        for f in l.files {
            if !self.open_path_with(f.path.clone(), None) {
                continue;
            }
            let t = &mut self.tabs[self.active];
            if l.read_only {
                t.ws.read_only = true;
            }
            if let Some(line) = f.line {
                t.ws.goto = Some((line.max(1), f.col));
            }
        }
    }

    fn restore_session(&mut self) {
        // A leftover range journal is reported, not asked about, while the
        // session's tabs open (their hot-exit changes must apply).
        self.ft.restoring = true;
        self.restore_session_tabs();
        self.ft.restoring = false;
        self.ft_sweep_stale_temps();
    }

    fn restore_session_tabs(&mut self) {
        let Some(dir) = session::session_dir() else {
            return;
        };
        let Some(s) = SessionFile::load(&dir) else {
            return;
        };
        self.ws.crashed = !s.clean_exit;
        let full = self.settings.workspace.restore_session;
        let mut recovered = 0;
        let mut active = None;
        for (i, t) in s.tabs.iter().enumerate() {
            let rec = t.recovery.as_ref().and_then(|name| {
                let p = dir.join(name);
                match read_recovery(&p) {
                    Ok(r) => Some(r),
                    Err(e) => {
                        // Kept aside (never deleted): it may still be
                        // readable by hand.
                        let kept = session::set_aside(&p, "dañado");
                        self.errors.push_back(format!(
                            "No se pudieron leer los cambios sin guardar de «{}»:\n{e}{}",
                            t.path
                                .as_ref()
                                .map_or_else(|| "Sin título".into(), |p| p.display().to_string()),
                            kept.map_or_else(String::new, |k| format!(
                                "\nSe conservan en {}",
                                k.display()
                            ))
                        ));
                        None
                    }
                }
            });
            if !full && rec.is_none() {
                continue;
            }
            let staged = rec
                .as_ref()
                .and_then(|(h, _)| h.staged.clone())
                .filter(|s| s.is_file());
            let ok = match &t.path {
                Some(p) if staged.is_some() => {
                    let (h, _) = rec.as_ref().expect("staged recovery");
                    self.open_staged_tab(p, staged.as_deref().expect("staged"), h)
                }
                Some(p) => {
                    let enc = rec
                        .as_ref()
                        .and_then(|(h, _)| h.read_encoding.as_deref())
                        .or(t.open_encoding.as_deref())
                        .and_then(encoding_by_name);
                    let binary = t.binary || rec.as_ref().is_some_and(|(h, _)| h.binary);
                    self.open_path_full(p.clone(), enc, binary.then_some(true))
                }
                None if rec.is_some() => {
                    self.new_tab();
                    let tab = &mut self.tabs[self.active];
                    tab.untitled = t.untitled.max(1);
                    self.next_untitled = self.next_untitled.max(t.untitled + 1);
                    true
                }
                None => false,
            };
            if !ok {
                if let Some(r) = &t.range {
                    self.ft_range_not_restored(r);
                }
                // The file cannot be opened: its unsaved changes are never
                // dropped with it.
                if let (Some(name), Some((h, delta))) = (&t.recovery, rec) {
                    if self.keep_unopened_recovery(&dir, name, t, h, delta) {
                        recovered += 1;
                    }
                }
                continue;
            }
            if s.active == i {
                active = Some(self.active);
            }
            if let Some(r) = &t.range {
                self.ft_restore_range(self.active, r);
            }
            let tab = &mut self.tabs[self.active];
            tab.ws.pinned = t.pinned;
            tab.ws.read_only |= t.read_only;
            tab.ws.view = Some((t.anchor, t.caret, t.top_line));
            tab.ws.language = t.language.clone();
            tab.view.group = t.group.min(super::views::MAX_GROUPS as u8 - 1);
            let extra = ViewRestore {
                bookmarks: t.bookmarks.clone(),
                folds: t.folds.clone(),
                split: t.split.clone(),
                hex: t.hex,
            };
            tab.ws.restore = (!extra.is_empty()).then_some(extra);
            if let Some(name) = &t.recovery {
                if rec.is_some() {
                    tab.ws.uid = name.trim_end_matches(".rec").to_string();
                }
            }
            if staged.is_some() {
                // The content is the staged copy itself: nothing to apply.
                recovered += 1;
            } else if let Some(r) = rec {
                tab.ws.pending = Some(r);
                recovered += 1;
            }
        }
        if let Some(a) = active {
            self.active = a;
        }
        self.normalize_groups();
        self.sort_pinned_first();
        if recovered > 0 {
            self.set_message(if self.ws.crashed {
                format!("Se han recuperado los cambios sin guardar de {recovered} documento(s) tras un cierre inesperado")
            } else {
                format!("Se han restaurado los cambios sin guardar de {recovered} documento(s)")
            });
        }
    }

    /// Restores the document of an in-place save interrupted by a crash
    /// from its staged copy (the file itself may be half written).
    fn open_staged_tab(&mut self, path: &Path, staged: &Path, h: &RecoveryHeader) -> bool {
        let enc = h.encoding.as_deref().and_then(encoding_by_name);
        let opts = myedit_core::OpenOptions {
            read_mode: self.settings.large_file_reads.read_mode(),
            binary: h.binary,
            encoding: enc.filter(|_| !h.binary),
            ..Default::default()
        };
        match myedit_core::Document::open_staged(staged, path, &opts) {
            Ok(mut doc) => {
                if let Some(e) = enc {
                    doc.set_encoding(e, h.bom);
                }
                if let Some(le) = h.eol.as_deref().and_then(eol_from_str) {
                    doc.set_line_ending(le);
                }
                let tab = Tab {
                    view: super::views::TabView::in_group(self.new_tab_group()),
                    ..Tab::new(self.next_id, doc, 0)
                };
                self.next_id += 1;
                self.tabs.push(tab);
                self.active = self.tabs.len() - 1;
                if h.binary {
                    self.tabs[self.active].view.hex = Some(crate::hexview::HexView::at(0));
                }
                self.errors.push_back(format!(
                    "Se estaba guardando «{}» cuando se cerró My Edit de forma inesperada: el archivo puede haber quedado incompleto. Se ha recuperado el contenido que se estaba guardando; vuelve a guardarlo.",
                    path.display()
                ));
                true
            }
            Err(e) => {
                self.errors.push_back(format!(
                    "No se pudo recuperar el guardado interrumpido de «{}»:\n{e}",
                    path.display()
                ));
                false
            }
        }
    }

    /// The file of a session tab with unsaved changes cannot be opened
    /// (deleted, moved, no access): a full-text recovery opens as an
    /// untitled document; any other is kept aside (`.rec.pendiente`) and
    /// reported. Returns true if the changes are shown in a tab.
    fn keep_unopened_recovery(
        &mut self,
        dir: &Path,
        name: &str,
        t: &TabState,
        h: RecoveryHeader,
        delta: EditDelta,
    ) -> bool {
        let shown = t
            .path
            .as_ref()
            .map_or_else(|| "Sin título".into(), |p| p.display().to_string());
        if h.is_full_text() {
            let mut doc = myedit_core::Document::new();
            if apply_recovery(&mut doc, &h, &delta).is_ok() {
                self.new_tab();
                let tab = &mut self.tabs[self.active];
                tab.doc = doc;
                tab.ws.uid = name.trim_end_matches(".rec").to_string();
                let title = tab.title();
                self.errors.push_back(format!(
                    "No se pudo abrir «{shown}»: sus cambios sin guardar están en «{title}»."
                ));
                return true;
            }
        }
        let kept = session::set_aside(&dir.join(name), "pendiente");
        self.errors.push_back(format!(
            "No se pudo abrir «{shown}» para aplicarle sus cambios sin guardar.{}",
            kept.map_or_else(String::new, |k| format!(
                "\nSe conservan en {}.",
                k.display()
            ))
        ));
        false
    }

    // ------------------------------------------------------------------
    // Per frame
    // ------------------------------------------------------------------

    /// Early in the frame (before shortcuts and the editor see the input).
    pub(super) fn ws_before_frame(&mut self, ctx: &Context, now: f64) {
        // A window started while another was closing (e.g. the restart after
        // an update) takes over the session once the old one is gone.
        if !self.ws.primary && now < PRIMARY_RETRY_SECS && now >= self.ws.next_primary_try {
            self.ws.next_primary_try = now + 0.5;
            if self.try_become_primary(ctx) {
                self.restore_session();
                self.ws.session_dirty = true;
            }
        }
        if !self.ws.primary && now < PRIMARY_RETRY_SECS {
            ctx.request_repaint_after(std::time::Duration::from_millis(500));
        }
        // While the window is closing (asking about unsaved changes
        // included), other launches open their own window (L4).
        self.ws_set_closing(self.exiting || self.ws.exit_saved);
        // Files forwarded by another launch.
        if self.ws_take_forwarded() {
            ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(ViewportCommand::Focus);
        }
        // Pastes: recorded in the history; transformed when asked to.
        let pastes: Vec<String> = ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|e| match e {
                    Event::Paste(t) => Some(t.clone()),
                    _ => None,
                })
                .collect()
        });
        for t in &pastes {
            self.ws.clip.push(t);
        }
        // An empty clipboard sends no paste: the request expires.
        if self.ws.paste_mode.is_some_and(|(_, t)| now - t > 2.0) {
            self.ws.paste_mode = None;
        }
        if let (Some((mode, _)), Some(text)) = (self.ws.paste_mode, pastes.first().cloned()) {
            self.ws.paste_mode = None;
            ctx.input_mut(|i| i.events.retain(|e| !matches!(e, Event::Paste(_))));
            self.paste_transformed(mode, &text);
        }
        self.ws_poll_tabs(ctx, now);
        self.poll_eol_job();
        self.poll_verify();
        self.ws_autosave(now, false);
        self.process_queues();
    }

    /// At the end of the frame.
    pub(super) fn ws_after_frame(&mut self, ctx: &Context) {
        let copied: Vec<String> = ctx.output(|o| {
            o.commands
                .iter()
                .filter_map(|c| match c {
                    OutputCommand::CopyText(t) => Some(t.clone()),
                    _ => None,
                })
                .collect()
        });
        for t in &copied {
            self.ws.clip.push(t);
        }
        if let Some(id) = self.cmds.last_run {
            if !id.starts_with("edit.repeat") {
                self.ws.repeatable = Some(id);
            }
        }
        if self.settings.workspace.auto_copy {
            self.auto_copy(ctx);
        }
        if self.ws.saver.busy() || self.ws.eol_job.is_some() || self.ws.verify.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
    }

    fn auto_copy(&mut self, ctx: &Context) {
        if ctx.input(|i| i.pointer.any_down()) {
            return;
        }
        let tab = &self.tabs[self.active];
        let sel = tab.ed.selection();
        let key = (tab.id, sel.clone());
        if self.ws.auto_copy_last.as_ref() == Some(&key) {
            return;
        }
        self.ws.auto_copy_last = Some(key);
        if !sel.is_empty() && sel.end - sel.start <= crate::clip_history::MAX_ENTRY_BYTES as u64 {
            let t = tab.doc.text(sel).into_owned();
            self.ws.clip.push(&t);
            ctx.copy_text(t);
        }
    }

    /// Deferred per-tab work: recovered changes, restored views,
    /// command-line positions, open warnings, durations, auto reload.
    fn ws_poll_tabs(&mut self, ctx: &Context, _now: f64) {
        let mut msgs = Vec::new();
        let mut errors = Vec::new();
        let mut reload = Vec::new();
        let show_durations = self.settings.workspace.show_durations;
        let warn = self.settings.workspace.open_warnings;
        let auto_reload = self.settings.workspace.auto_reload && !self.exiting;
        let active_id = self.tabs[self.active].id;
        let mut goto = None;
        let mut unopened = Vec::new();
        let mut kept_recs = Vec::new();
        for (i, tab) in self.tabs.iter_mut().enumerate() {
            // An in-place save recorded its staged copy as the recovery
            // file: reference it in the session right away; once the save
            // is over, the normal recovery file is written again.
            if tab.ws.staged_flag.swap(false, Ordering::SeqCst) {
                tab.ws.staged_rec = true;
                self.ws.session_now = true;
            }
            if tab.ws.staged_rec && !tab.doc.is_saving() {
                tab.ws.staged_rec = false;
                tab.ws.written = None;
                self.ws.session_now = true;
            }
            let state = tab.doc.load_state();
            let loaded = !matches!(
                state,
                LoadState::Copying { .. } | LoadState::Transcoding { .. }
            );
            if matches!(state, LoadState::Failed(_)) {
                // Recovered changes of a file that failed to load are kept.
                if let Some(r) = tab.ws.pending.take() {
                    unopened.push((i, r));
                }
                continue;
            }
            if loaded {
                if let Some((h, delta)) = tab.ws.pending.take() {
                    match apply_recovery(&mut tab.doc, &h, &delta) {
                        Ok(()) => tab.ws.written = None,
                        Err(e) => {
                            // Never deleted: set aside (out of the session
                            // cleanup's way) or, if that fails, kept under
                            // its name for as long as this window runs and
                            // the tab writes its recovery elsewhere.
                            let rec = session::session_dir()
                                .map(|d| d.join(format!("{}.rec", tab.ws.uid)))
                                .filter(|p| p.exists());
                            let kept = rec.map(|p| match session::set_aside(&p, "rechazado") {
                                Some(to) => to,
                                None => {
                                    kept_recs.push(format!("{}.rec", tab.ws.uid));
                                    tab.ws.uid = TabWs::default().uid;
                                    p
                                }
                            });
                            errors.push(format!(
                                "No se han aplicado los cambios sin guardar de «{}»: {e}.\nLa pestaña muestra el archivo tal como está ahora en disco, SIN esos cambios.{}",
                                tab.title(),
                                kept.map_or_else(String::new, |p| format!(
                                    "\nLos cambios no se han borrado: se conservan en {}",
                                    p.display()
                                ))
                            ));
                        }
                    }
                }
                if let Some((a, c, top)) = tab.ws.view.take() {
                    tab.ed.restore_view(&mut tab.doc, a, c, top);
                }
                if let Some(r) = tab.ws.restore.take() {
                    Self::apply_view_restore(tab, r);
                }
                if tab.ws.warn_pending {
                    tab.ws.warn_pending = false;
                    if warn {
                        let n = tab.doc.byte_len().min(1 << 20);
                        let sample = tab.doc.bytes(0..n);
                        let w = open_warnings(&sample, n == tab.doc.byte_len());
                        if !w.is_empty() {
                            msgs.push(format!("Aviso: «{}» {}", tab.title(), w.join("; ")));
                        }
                    }
                }
                if tab.ws.goto.is_some() && tab.id == active_id {
                    goto = tab.ws.goto.take();
                }
            }
            // Durations.
            if tab.doc.is_saving() {
                tab.ws.save_started.get_or_insert_with(Instant::now);
            } else if let Some(t0) = tab.ws.save_started.take() {
                if show_durations {
                    msgs.push(format!(
                        "Guardado «{}» en {:.2} s",
                        tab.title(),
                        t0.elapsed().as_secs_f64()
                    ));
                }
            }
            if !tab.ws.load_reported && matches!(state, LoadState::Ready) {
                tab.ws.load_reported = true;
                if show_durations && tab.doc.path().is_some() {
                    msgs.push(format!(
                        "«{}» abierto e indexado en {:.2} s",
                        tab.title(),
                        tab.ws.load_started.elapsed().as_secs_f64()
                    ));
                }
            }
            if auto_reload
                && tab.ext_changed
                && !tab.doc.is_dirty()
                && !tab.doc.is_saving()
                && tab.ws.pending.is_none()
                && tab.ws.reload_failed.as_ref().is_none_or(|failed| {
                    // Not again for the same file state after a failure.
                    *failed != tab.doc.path().and_then(super::file_stamp)
                })
            {
                reload.push(i);
            }
        }
        for m in msgs {
            self.set_message(m);
        }
        self.errors.extend(errors);
        self.ws.kept_recs.extend(kept_recs);
        for (i, (h, delta)) in unopened {
            let t = &self.tabs[i];
            let state = TabState {
                path: t.doc.path().map(Path::to_path_buf),
                untitled: t.untitled,
                ..Default::default()
            };
            let name = format!("{}.rec", t.ws.uid);
            if let Some(dir) = session::session_dir() {
                self.keep_unopened_recovery(&dir, &name, &state, h, delta);
            }
        }
        for i in reload {
            if self.reload_tab(i) {
                let name = self.tabs[i].title();
                self.set_message(format!("«{name}» se ha recargado porque cambió en disco"));
            }
        }
        if let Some((line, col)) = goto {
            self.goto_line(line - 1);
            if let Some(col) = col {
                let tab = &mut self.tabs[self.active];
                if let Some(r) = tab.doc.line_range(line - 1) {
                    let text = tab.doc.text(r.clone());
                    let off: usize = text
                        .char_indices()
                        .nth((col.max(1) - 1) as usize)
                        .map_or(text.len(), |(o, _)| o);
                    tab.ed.set_caret(&mut tab.doc, r.start + off as u64, false);
                }
            }
        }
        let _ = ctx;
    }

    /// Applies tab `i`'s lock (read-only...) to its editor now instead of
    /// at the next frame.
    pub(super) fn sync_lock(&mut self, i: usize) {
        let replacing = self.replace_job.as_ref().map(|j| j.tab);
        let t = &mut self.tabs[i];
        let r = t.lock_reason(replacing == Some(t.id));
        t.ed.set_read_only(r);
    }

    /// Reloads tab `i` from disk (as "Recargar desde el disco"); false if
    /// it failed (reported).
    pub(super) fn reload_tab(&mut self, i: usize) -> bool {
        let prev = self.active;
        self.active = i;
        let ok = self.reload_active();
        self.active = prev.min(self.tabs.len() - 1);
        ok
    }

    /// Reloads with the tab's forced encoding, if any (used by
    /// `reload_active`).
    pub(super) fn reload_doc(tab: &mut Tab) -> std::io::Result<()> {
        match tab.ws.read_encoding {
            Some(e) => tab.doc.reload_with_encoding(e),
            None => tab.doc.reload(),
        }
    }

    // ------------------------------------------------------------------
    // Session and recovery files
    // ------------------------------------------------------------------

    /// Whether `tab`'s unsaved changes can be kept by hot exit.
    pub(super) fn recoverable(tab: &Tab) -> bool {
        if !tab.doc.is_dirty() {
            return true;
        }
        if (tab.ws.staged_rec || tab.ws.staged_flag.load(Ordering::SeqCst)) && tab.doc.is_saving() {
            // The staged copy of the running in-place save is on disk.
            return true;
        }
        if tab.ws.rec_failed == Some(tab.doc.version()) {
            return false;
        }
        if matches!(
            tab.doc.load_state(),
            LoadState::Copying { .. } | LoadState::Transcoding { .. } | LoadState::Failed(_)
        ) {
            return false;
        }
        tab.doc.delta_base_is_file() || tab.doc.byte_len() <= MAX_FULL_TEXT
    }

    /// Hot exit applies (closing without asking keeps the changes).
    pub(super) fn hot_exit(&self) -> bool {
        self.ws.primary && self.settings.workspace.hot_exit
    }

    fn session_tabs(&self) -> (Vec<TabState>, usize) {
        let mut v = Vec::new();
        let mut active = 0;
        for (i, t) in self.tabs.iter().enumerate() {
            let dirty = t.has_unsaved();
            if t.doc.path().is_none() && !dirty {
                continue;
            }
            let range = t.range.as_ref().map(|r| r.to_state());
            if range == Some(None) {
                // The fixed-width view is a throwaway copy: not restored.
                continue;
            }
            if i == self.active {
                active = v.len();
            }
            let (anchor, caret, top) =
                t.ws.view
                    .unwrap_or_else(|| (t.ed.anchor(), t.ed.caret(), t.ed.view_top().0));
            // Not restored yet (still loading): what the session had.
            let extra = t.ws.restore.clone().unwrap_or_else(|| Self::view_state(t));
            v.push(TabState {
                path: t.doc.path().map(Path::to_path_buf),
                untitled: t.untitled,
                caret,
                anchor,
                top_line: top,
                pinned: t.ws.pinned,
                read_only: t.ws.read_only,
                open_encoding: t.ws.read_encoding.map(|e| e.name().to_string()),
                // A recovery file already on disk stays referenced even when
                // the current version cannot be kept (closing asks): after
                // a crash it still holds the latest changes it could.
                recovery: (dirty && (Self::recoverable(t) || t.ws.written.is_some()))
                    .then(|| format!("{}.rec", t.ws.uid)),
                language: t.ws.language.clone(),
                bookmarks: extra.bookmarks,
                folds: extra.folds,
                group: t.view.group,
                split: extra.split,
                hex: extra.hex,
                binary: t.doc.is_binary(),
                range: range.flatten(),
            });
        }
        (v, active)
    }

    /// Bookmarks, folds, split and hex state of a loaded tab.
    fn view_state(t: &Tab) -> ViewRestore {
        // Bookmarks need the document's text (their anchors).
        let ready = matches!(
            t.doc.load_state(),
            LoadState::Ready | LoadState::Indexing { .. }
        );
        ViewRestore {
            bookmarks: if ready {
                t.bookmarks.save(&t.doc)
            } else {
                Vec::new()
            },
            folds: folds_of(&t.ed),
            split: t.view.split.as_ref().map(|s| {
                let (top_line, _) = s.other.scroll_pos();
                session::SplitState {
                    vertical: s.vertical,
                    ratio_permille: (s.ratio.clamp(0.1, 0.9) * 1000.0).round() as u32,
                    active_second: s.active_second,
                    caret: s.other.caret(),
                    top_line,
                    folds: folds_of(&s.other),
                }
            }),
            hex: t.view.hex.as_ref().map(|h| h.caret()),
        }
    }

    /// Puts back the bookmarks, folds, split and hex view of a session tab
    /// (its document has loaded).
    fn apply_view_restore(tab: &mut Tab, r: ViewRestore) {
        if !r.bookmarks.is_empty() {
            tab.bookmarks.restore(&tab.doc, &r.bookmarks);
        }
        restore_folds(&mut tab.ed, &tab.doc, &r.folds);
        if let Some(s) = r.split {
            let mut other = crate::editor::Editor::default();
            let c = s.caret.min(tab.doc.byte_len());
            other.restore_view(&mut tab.doc, c, c, s.top_line);
            restore_folds(&mut other, &tab.doc, &s.folds);
            tab.view.split = Some(super::views::Split::restored(
                other,
                s.vertical,
                s.ratio_permille as f32 / 1000.0,
                s.active_second,
                tab.doc.version(),
                tab.ed.scroll_pos(),
            ));
        }
        if let Some(c) = r.hex {
            tab.view.hex = Some(crate::hexview::HexView::at(c.min(tab.doc.byte_len())));
        }
    }

    /// Outcomes of background recovery writes: a failed one is written
    /// again at the next autosave (and reported once).
    fn poll_saver_results(&mut self) {
        for (id, version, err) in self.ws.saver.take_results() {
            let Some(i) = self.tab_index(id) else {
                continue;
            };
            let t = &mut self.tabs[i];
            match err {
                None => t.ws.rec_error_reported = false,
                Some(e) => {
                    if t.ws.written == Some(version) {
                        t.ws.written = None;
                        t.ws.written_base = None;
                    }
                    if !std::mem::replace(&mut t.ws.rec_error_reported, true) {
                        let name = t.title();
                        self.set_message(format!(
                            "No se pudo guardar la copia de recuperación de «{name}»: {e}"
                        ));
                    }
                }
            }
        }
    }

    /// Whether tab `t`'s recovery file on disk is a delta whose base is no
    /// longer the file on disk (replaced or changed by another program):
    /// it could not be applied after a crash, so it must be rewritten.
    fn written_delta_stale(t: &Tab) -> bool {
        t.ws.written_base.is_some() && !t.doc.is_saving() && !t.doc.delta_base_is_file()
    }

    /// Recovery jobs for the changed documents not written yet (or whose
    /// written delta lost its base on disk).
    fn recovery_jobs(&mut self, dir: &Path) -> Vec<RecoveryJob> {
        let mut jobs = Vec::new();
        for t in &mut self.tabs {
            t.ws.rec_urgent = false;
            if !t.doc.is_dirty() || t.ws.pending.is_some() || !Self::recoverable(t) {
                continue;
            }
            if t.ws.written == Some(t.doc.version()) && !Self::written_delta_stale(t) {
                continue;
            }
            let base = t.doc.delta_base_is_file();
            if !base && t.doc.byte_len() > MAX_FULL_TEXT {
                // Too big for a full-text copy: an in-place save's staged
                // copy (if any) stays the recovery file.
                continue;
            }
            // The delta needs a fingerprint of the very file the document
            // read; a file replaced since (or unreadable) means full text.
            let header = header_for(&t.doc, t.ws.read_encoding, base);
            let delta = base && header.fingerprint.is_some();
            if !delta && t.doc.byte_len() > MAX_FULL_TEXT {
                // Not recoverable now: closing asks to save this version.
                t.ws.rec_failed = Some(t.doc.version());
                continue;
            }
            let seq = t.ws.next_rec_seq();
            t.ws.written_base = header.fingerprint.filter(|_| delta);
            jobs.push(RecoveryJob {
                tab: t.id,
                version: t.doc.version(),
                file: dir.join(format!("{}.rec", t.ws.uid)),
                header,
                snapshot: t.doc.snapshot(),
                base_is_file: delta,
                seq,
                gate: Arc::clone(&t.ws.rec_gate),
            });
            t.ws.written = Some(t.doc.version());
        }
        jobs
    }

    /// Recovery file names the session cleanup must not delete: the ones
    /// `tabs` reference, those of tabs being saved (an in-place save may be
    /// writing its staged recovery right now) and those kept after a
    /// failed restore (whose setting aside is retried first: under its own
    /// name, a later session would not know to keep it).
    fn rec_keep(&mut self, dir: &Path, tabs: &[TabState]) -> Vec<String> {
        self.ws.kept_recs.retain(|n| {
            session::set_aside(&dir.join(n), "rechazado").is_none() && dir.join(n).exists()
        });
        let mut keep: Vec<String> = tabs.iter().filter_map(|t| t.recovery.clone()).collect();
        keep.extend(
            self.tabs
                .iter()
                .filter(|t| t.doc.is_saving())
                .map(|t| format!("{}.rec", t.ws.uid)),
        );
        keep.extend(self.ws.kept_recs.iter().cloned());
        keep
    }

    /// Writes the session file (not marked clean) and deletes recovery
    /// files nobody references.
    fn write_session(&mut self, dir: &Path) {
        let _ = fs::create_dir_all(dir);
        let (tabs, active) = self.session_tabs();
        let keep = self.rec_keep(dir, &tabs);
        let s = SessionFile {
            version: 1,
            clean_exit: false,
            active,
            tabs,
        };
        if s.save(dir).is_ok() {
            self.ws.session_dirty = false;
            self.ws.session_now = false;
            // Never while the writer runs: it renames its temp files later.
            if !self.ws.saver.busy() {
                session::remove_stale(dir, &keep);
            }
        }
    }

    /// Writes recovery files for changed documents and the session file
    /// when due (and the session file at once after a save changed what it
    /// references). `force`: also when nothing seems due, waiting for the
    /// background writer (used by tests; the exit uses `ws_exit_save`).
    pub(super) fn ws_autosave(&mut self, now: f64, force: bool) {
        // After the exit save (clean session written) frames keep running
        // until the window closes: nothing may overwrite it (a session
        // write would mark it not clean again).
        if !self.ws.primary || self.ws.exit_saved || self.allow_close {
            return;
        }
        self.poll_saver_results();
        let (autosave_files, files_min) = (
            self.settings.workspace.autosave_files,
            self.settings.workspace.autosave_files_min,
        );
        // Saving files is never part of closing (H4): only while running.
        if autosave_files && !force && !self.exiting && now >= self.ws.next_file_autosave {
            if self.ws.next_file_autosave > 0.0 {
                for i in 0..self.tabs.len() {
                    let t = &self.tabs[i];
                    if t.doc.is_dirty()
                        && t.doc.path().is_some()
                        && !t.doc.is_saving()
                        && !t.ws.read_only
                    {
                        self.save_tab(i, false);
                    }
                }
            }
            self.ws.next_file_autosave = now + f64::from(files_min.max(1)) * 60.0;
        }
        let Some(dir) = session::session_dir() else {
            return;
        };
        let secs = self.settings.workspace.autosave_secs;
        let urgent = self.tabs.iter().any(|t| t.ws.rec_urgent);
        let due = force || urgent || (secs != 0 && now >= self.ws.next_autosave);
        if !due || (!force && self.ws.saver.busy()) {
            if self.ws.session_now {
                self.write_session(&dir);
            }
            return;
        }
        self.ws.next_autosave = now + f64::from(secs.max(1));
        if force {
            self.ws.saver.wait();
            self.poll_saver_results();
        }
        let _ = fs::create_dir_all(&dir);
        let jobs = self.recovery_jobs(&dir);
        self.write_session(&dir);
        if force {
            for j in jobs {
                let (id, version) = (j.tab, j.version);
                if j.run().is_err() {
                    if let Some(i) = self.tab_index(id) {
                        if self.tabs[i].ws.written == Some(version) {
                            self.tabs[i].ws.written = None;
                            self.tabs[i].ws.written_base = None;
                        }
                    }
                }
            }
        } else if !jobs.is_empty() && !self.ws.saver.start(jobs) {
            for t in &mut self.tabs {
                t.ws.written = None;
                t.ws.written_base = None;
            }
        }
    }

    /// The last session save before closing: recovery files of the
    /// changed documents (hot exit) and the session file, marked clean.
    /// Returns the ids of tabs whose unsaved changes could NOT be kept
    /// (their recovery file or the session file failed to write): they
    /// are marked not recoverable, so closing asks to save them instead.
    pub(super) fn ws_exit_save(&mut self) -> Vec<u64> {
        let mut failed = Vec::new();
        if !self.ws.primary {
            return failed;
        }
        let hot = self.hot_exit();
        let Some(dir) = session::session_dir() else {
            if hot {
                for t in &mut self.tabs {
                    if t.doc.is_dirty() {
                        t.ws.rec_failed = Some(t.doc.version());
                        failed.push(t.id);
                    }
                }
            }
            return failed;
        };
        let _ = fs::create_dir_all(&dir);
        if hot {
            self.ws.saver.wait();
            self.poll_saver_results();
            for j in self.recovery_jobs(&dir) {
                let (id, version) = (j.tab, j.version);
                if j.run().is_err() {
                    if let Some(i) = self.tab_index(id) {
                        let t = &mut self.tabs[i];
                        t.ws.written = None;
                        t.ws.written_base = None;
                        t.ws.rec_failed = Some(version);
                        failed.push(id);
                    }
                }
            }
        }
        let (mut tabs, active) = self.session_tabs();
        if !hot {
            for t in &mut tabs {
                t.recovery = None;
            }
        }
        if !self.settings.workspace.restore_session {
            tabs.retain(|t| t.recovery.is_some());
        }
        let keep = self.rec_keep(&dir, &tabs);
        let s = SessionFile {
            version: 1,
            clean_exit: true,
            active,
            tabs,
        };
        match s.save(&dir) {
            Ok(()) => session::remove_stale(&dir, &keep),
            Err(_) if hot => {
                // Nothing references the recovery files: none is kept.
                for t in &mut self.tabs {
                    if t.doc.is_dirty() && !failed.contains(&t.id) {
                        t.ws.rec_failed = Some(t.doc.version());
                        failed.push(t.id);
                    }
                }
            }
            Err(_) => {}
        }
        failed
    }

    /// The window is closing for good: last session save, marked clean.
    /// Idempotent: the close flow calls it (after `ws_exit_save` succeeded)
    /// and `on_exit` again for other ways out, always before the plug-ins
    /// are shut down (their exit watchdog must not cut a session save
    /// short). Without the close flow nobody can be asked: changes whose
    /// recovery fails are lost then.
    ///
    /// Launches still queued (accepted just before closing was set; none
    /// can arrive after it) are opened in a new window: this one is going
    /// away and their clients were told they were delivered.
    pub(super) fn ws_on_exit(&mut self) {
        if !self.ws.primary {
            return;
        }
        self.ws_set_closing(true);
        if let Some(s) = &self.ws.server {
            while let Some(l) = s.try_recv() {
                if !l.files.is_empty() {
                    let _ = crate::instance::relaunch(&l);
                }
            }
        }
        if std::mem::replace(&mut self.ws.exit_saved, true) {
            return;
        }
        let _ = self.ws_exit_save();
    }

    // ------------------------------------------------------------------
    // Tabs
    // ------------------------------------------------------------------

    /// Remembers tab `idx` (about to close) for "Reabrir pestaña cerrada".
    pub(super) fn remember_closed(&mut self, idx: usize) {
        let t = &self.tabs[idx];
        if let Some(p) = t.doc.path() {
            self.ws.closed.retain(|c| c.path != p);
            self.ws.closed.push(ClosedTab {
                path: p.to_path_buf(),
                caret: t.ed.caret(),
                top_line: t.ed.view_top().0,
            });
            if self.ws.closed.len() > MAX_CLOSED {
                self.ws.closed.remove(0);
            }
        }
        self.ws.session_dirty = true;
    }

    pub(super) fn reopen_closed(&mut self, k: Option<usize>) {
        let Some(i) = k.or_else(|| self.ws.closed.len().checked_sub(1)) else {
            self.set_message("No hay pestañas cerradas que reabrir");
            return;
        };
        if i >= self.ws.closed.len() {
            return;
        }
        let c = self.ws.closed.remove(i);
        if self.open_path_with(c.path.clone(), None) {
            let t = &mut self.tabs[self.active];
            t.ws.view = Some((c.caret, c.caret, c.top_line));
        }
    }

    /// Keeps pinned tabs before the others (stable), following the active
    /// tab.
    pub(super) fn sort_pinned_first(&mut self) {
        // A restored session whose files are all gone leaves no tab yet.
        let Some(active) = self.tabs.get(self.active).map(|t| t.id) else {
            return;
        };
        self.tabs.sort_by_key(|t| !t.ws.pinned);
        self.active = self.tab_index(active).unwrap_or(0);
    }

    pub(super) fn move_tab(&mut self, from: usize, to: usize) {
        if from >= self.tabs.len() || to >= self.tabs.len() || from == to {
            return;
        }
        let active = self.tabs[self.active].id;
        let t = self.tabs.remove(from);
        self.tabs.insert(to, t);
        self.active = self.tab_index(active).unwrap_or(0);
        self.sort_pinned_first();
        self.ws.session_dirty = true;
    }

    pub(super) fn toggle_pin(&mut self, idx: usize) {
        let t = &mut self.tabs[idx];
        t.ws.pinned = !t.ws.pinned;
        self.sort_pinned_first();
        self.ws.session_dirty = true;
    }

    /// Sorts the tabs (pinned ones stay first).
    pub(super) fn sort_tabs(&mut self, by: TabSort) {
        let active = self.tabs[self.active].id;
        let key = |t: &Tab| -> (bool, bool, String, String) {
            let name = t.title().to_lowercase();
            // Untitled documents go after the files when sorting by a
            // property of the file (in their number order).
            let no_file = by != TabSort::Name && t.doc.path().is_none();
            let name = if no_file {
                format!("{:010}", t.untitled)
            } else {
                name
            };
            let second = match by {
                TabSort::Name => String::new(),
                TabSort::Type => t
                    .doc
                    .path()
                    .and_then(|p| p.extension())
                    .map(|e| e.to_string_lossy().to_lowercase())
                    .unwrap_or_default(),
                TabSort::Path => t
                    .doc
                    .path()
                    .map(|p| p.to_string_lossy().to_lowercase())
                    .unwrap_or_default(),
                TabSort::Modified => {
                    let m = t
                        .doc
                        .path()
                        .and_then(|p| fs::metadata(p).ok())
                        .and_then(|m| m.modified().ok())
                        .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_secs());
                    format!("{:020}", u64::MAX - m)
                }
            };
            match by {
                TabSort::Name => (!t.ws.pinned, false, name, second),
                _ => (!t.ws.pinned, no_file, second, name),
            }
        };
        self.tabs.sort_by_key(key);
        self.active = self.tab_index(active).unwrap_or(0);
        self.ws.session_dirty = true;
    }

    /// Closes the tabs `ids` one after another (unsaved ones ask first).
    pub(super) fn queue_close(&mut self, ids: Vec<u64>) {
        self.ws.close_queue = ids;
        self.ws.close_queue.reverse();
    }

    /// Ids of the tabs selected by a close variant around `idx`.
    pub(super) fn tabs_to_close(&self, idx: usize, which: CloseWhich) -> Vec<u64> {
        self.tabs
            .iter()
            .enumerate()
            .filter(|(i, t)| {
                !t.ws.pinned
                    && match which {
                        CloseWhich::All => true,
                        CloseWhich::Others => *i != idx,
                        CloseWhich::Right => *i > idx,
                        CloseWhich::Left => *i < idx,
                        CloseWhich::Unmodified => !t.has_unsaved(),
                    }
            })
            .map(|(_, t)| t.id)
            .collect()
    }

    fn process_queues(&mut self) {
        if self.dialog.is_some() || !self.errors.is_empty() {
            return;
        }
        if let Some(id) = self.ws.save_queue.pop() {
            if let Some(i) = self.tab_index(id) {
                if self.tabs[i].doc.is_dirty() && !self.tabs[i].doc.is_saving() {
                    self.save_tab(i, false);
                }
            }
            return;
        }
        while let Some(id) = self.ws.close_queue.pop() {
            if let Some(i) = self.tab_index(id) {
                if self.tabs[i].close_after_save {
                    continue;
                }
                self.request_close(i);
                if self.dialog.is_some() {
                    return;
                }
            }
        }
    }

    /// "Guardar todo": files with a name now, untitled ones one by one.
    pub(super) fn save_all(&mut self) {
        let mut untitled = Vec::new();
        for i in 0..self.tabs.len() {
            let t = &self.tabs[i];
            if !t.doc.is_dirty() || t.doc.is_saving() {
                continue;
            }
            if t.doc.path().is_some() {
                self.save_tab(i, false);
            } else {
                untitled.push(t.id);
            }
        }
        untitled.reverse();
        self.ws.save_queue = untitled;
    }

    // ------------------------------------------------------------------
    // Opening, encodings, line endings
    // ------------------------------------------------------------------

    /// Encodings offered by the menus (configurable).
    pub(super) fn encoding_list(&self) -> Vec<Encoding> {
        let names = &self.settings.workspace.encodings;
        let v: Vec<Encoding> = names.iter().filter_map(|n| encoding_by_name(n)).collect();
        if v.is_empty() {
            default_encodings()
        } else {
            v
        }
    }

    /// "Volver a abrir con codificación": rereads the active file.
    pub(super) fn reopen_with_encoding(&mut self, enc: Option<Encoding>) {
        let idx = self.active;
        let tab = &self.tabs[idx];
        if tab.doc.path().is_none() {
            self.set_message("El documento no tiene archivo");
            return;
        }
        if tab.doc.is_binary() {
            self.set_message(BINARY_NO_CONVERT);
            return;
        }
        if tab.doc.is_dirty() {
            self.dialog = Some(Dialog::Workspace(WsDialog::ConfirmReopen {
                tab: tab.id,
                enc,
            }));
            return;
        }
        self.do_reopen(idx, enc);
    }

    pub(super) fn do_reopen(&mut self, idx: usize, enc: Option<Encoding>) {
        self.tabs[idx].ws.read_encoding = enc;
        self.reload_tab(idx);
        let t = &self.tabs[idx];
        self.set_message(format!(
            "«{}» se ha vuelto a abrir como {}",
            t.title(),
            t.doc.encoding().name()
        ));
    }

    /// "Convertir a codificación": the next save writes `enc`.
    pub(super) fn convert_encoding(&mut self, enc: Encoding) {
        if self.tabs[self.active].doc.is_binary() {
            self.set_message(BINARY_NO_CONVERT);
            return;
        }
        let t = &mut self.tabs[self.active];
        let bom = if enc == t.doc.encoding() {
            t.doc.has_bom()
        } else {
            enc.default_bom()
        };
        t.doc.set_encoding(enc, bom);
        t.ws.written = None;
        let name = t.title();
        self.set_message(format!(
            "«{name}» se guardará en {} al guardar (Ctrl+S)",
            enc.name()
        ));
    }

    pub(super) fn toggle_bom(&mut self) {
        if self.tabs[self.active].doc.is_binary() {
            self.set_message(BINARY_NO_CONVERT);
            return;
        }
        let t = &mut self.tabs[self.active];
        let enc = t.doc.encoding();
        if enc.bom().is_empty() {
            self.set_message(format!("{} no admite BOM", enc.name()));
            return;
        }
        let b = !t.doc.has_bom();
        t.doc.set_encoding(enc, b);
        t.ws.written = None;
    }

    /// Converts every line ending of the active document to `le` (one
    /// undo step; big documents in the background).
    pub(super) fn convert_eol(&mut self, le: LineEnding) {
        if self.ws.eol_job.is_some() {
            self.set_message("Ya hay una conversión de fin de línea en curso");
            return;
        }
        let replacing = self.replace_job.as_ref().map(|j| j.tab);
        let tab = &mut self.tabs[self.active];
        if let Some(r) = tab.lock_reason(replacing == Some(tab.id)) {
            self.set_message(r);
            return;
        }
        if tab.doc.is_binary() {
            self.set_message(BINARY_NO_CONVERT);
            return;
        }
        if matches!(
            tab.doc.load_state(),
            LoadState::Copying { .. } | LoadState::Transcoding { .. }
        ) {
            self.set_message("El documento aún se está cargando");
            return;
        }
        // Every line of the document changes: refused while narrowed, as
        // the inline conversion is (big documents too, before planning
        // in the background only to be refused when applying).
        if let Err(e) = tab.doc.check_editable_range(&(0..tab.doc.byte_len())) {
            self.set_message(crate::editor::edit_error_text(e));
            return;
        }
        let name = session::eol_to_str(le);
        if tab.doc.byte_len() <= EOL_INLINE {
            match tab.doc.convert_line_endings(le) {
                Ok(n) => {
                    tab.ed.reset(&tab.doc);
                    tab.clear_matches();
                    self.set_message(format!(
                        "Fin de línea: {} cambiados a {name} (se deshace con Ctrl+Z)",
                        format::num(n)
                    ));
                    self.editor_output(crate::editor::EditorOutput {
                        edited: true,
                        ..Default::default()
                    });
                }
                Err(e) => self.set_message(crate::editor::edit_error_text(e)),
            }
            return;
        }
        let snap = tab.doc.snapshot_for_replace();
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicU64::new(0));
        let (c2, p2) = (Arc::clone(&cancel), Arc::clone(&progress));
        let total = snap.len();
        let Ok(handle) = std::thread::Builder::new()
            .name("myedit-eol".into())
            .spawn(move || snap.plan_convert_line_endings(le, Some(&c2), Some(&p2)))
        else {
            self.set_message("No se pudo iniciar la conversión");
            return;
        };
        self.ws.eol_job = Some(EolJob {
            tab: tab.id,
            target: le,
            cancel,
            progress,
            total,
            handle,
        });
        self.set_message(format!("Convirtiendo los finales de línea a {name}…"));
    }

    fn poll_eol_job(&mut self) {
        if !self
            .ws
            .eol_job
            .as_ref()
            .is_some_and(|j| j.handle.is_finished())
        {
            return;
        }
        let Some(job) = self.ws.eol_job.take() else {
            return;
        };
        let plan = job.handle.join().ok().flatten();
        let Some(idx) = self.tab_index(job.tab) else {
            return;
        };
        let Some(plan) = plan else {
            self.set_message("Conversión de fin de línea cancelada");
            return;
        };
        let tab = &mut self.tabs[idx];
        match tab.doc.apply_replace_plan(plan) {
            Ok(n) => {
                tab.doc.set_line_ending(job.target);
                tab.ed.reset(&tab.doc);
                tab.clear_matches();
                self.set_message(format!(
                    "Fin de línea: {} cambiados a {} (se deshace con Ctrl+Z)",
                    format::num(n),
                    session::eol_to_str(job.target)
                ));
            }
            Err(e) => self.set_message(format!(
                "No se pudo convertir: {} (vuelve a intentarlo)",
                crate::editor::edit_error_text(e)
            )),
        }
    }

    /// Progress text and cancel flag of the running line ending conversion.
    pub(super) fn eol_job_status(&self) -> Option<(String, Arc<AtomicBool>)> {
        let j = self.ws.eol_job.as_ref()?;
        let p = if j.total == 0 {
            1.0
        } else {
            j.progress.load(Ordering::Relaxed) as f64 / j.total as f64
        };
        Some((
            format!("Convirtiendo fin de línea… {:.0} %", p * 100.0),
            Arc::clone(&j.cancel),
        ))
    }

    // ------------------------------------------------------------------
    // Files
    // ------------------------------------------------------------------

    /// Copies the file about to be overwritten according to the backup
    /// setting. Errors are reported but do not stop the save.
    /// Where the save of `target` should copy the file first (the copy is
    /// made by the save's background thread, see
    /// `myedit_core::SaveOptions::backup`); `None` when backups are off or
    /// skipped (reported).
    pub(super) fn backup_target(&mut self, target: &Path) -> Option<PathBuf> {
        let ws = &self.settings.workspace;
        if ws.backup == BackupMode::Off {
            return None;
        }
        let size = fs::metadata(target).ok().filter(|m| m.is_file())?.len();
        if size > MAX_BACKUP {
            self.set_message(format!(
                "Copia de seguridad omitida: el archivo ocupa más de {}",
                format::size(MAX_BACKUP)
            ));
            return None;
        }
        let t = crate::insert::now_local();
        let stamp = crate::insert::format_date("%Y-%m-%dT%H%M%S", &t);
        let dest = backup_path(target, ws.backup, ws.backup_dir.as_deref(), &stamp);
        if dest.is_none() {
            self.set_message("Copia de seguridad: elige la carpeta en Preferencias");
        }
        dest
    }

    /// Lets an in-place save of tab `idx` record its staged copy as the
    /// tab's recovery file before it starts overwriting the file (M7): a
    /// crash half-way then restores the content being saved.
    pub(super) fn set_staged_hook(&mut self, idx: usize) {
        let dir = session::session_dir().filter(|_| self.ws.primary);
        let t = &mut self.tabs[idx];
        let Some(dir) = dir else {
            t.doc.set_staged_save_hook(None);
            return;
        };
        let file = dir.join(format!("{}.rec", t.ws.uid));
        let flag = Arc::clone(&t.ws.staged_flag);
        let binary = t.doc.is_binary();
        // Numbered now (UI thread): every recovery job created before this
        // save is older and can never overwrite the staged recovery.
        let gate = Arc::clone(&t.ws.rec_gate);
        let seq = t.ws.next_rec_seq();
        t.doc
            .set_staged_save_hook(Some(Box::new(move |s: &myedit_core::StagedSave| {
                let header = RecoveryHeader {
                    path: Some(s.target.clone()),
                    staged: Some(s.staged.clone()),
                    encoding: Some(s.encoding.name().to_string()),
                    bom: s.bom,
                    eol: Some(session::eol_to_str(s.line_ending).to_string()),
                    binary,
                    ..Default::default()
                };
                fs::create_dir_all(&dir)?;
                // Not landed: a newer recovery (of later edits) is on disk.
                if session::write_staged_recovery(&gate, seq, &file, &header)? {
                    flag.store(true, Ordering::SeqCst);
                }
                Ok(())
            })));
    }

    pub(super) fn rename_file(&mut self, idx: usize, new_name: &str) -> Result<(), String> {
        let t = &mut self.tabs[idx];
        let Some(old) = t.doc.path().map(Path::to_path_buf) else {
            return Err("El documento no tiene archivo".into());
        };
        let name = new_name.trim();
        if name.is_empty() || name.contains(['/', '\\']) {
            return Err("Escribe solo el nombre nuevo, sin carpeta".into());
        }
        let new = old.with_file_name(name);
        if new == old {
            return Ok(());
        }
        // On a case-insensitive volume a change of case only names the
        // same file: allowed. Anything else that exists is never replaced.
        if new.exists() && !same_file(&old, &new) {
            return Err(format!("Ya existe «{}»", new.display()));
        }
        if t.doc.is_saving() {
            return Err("Espera a que termine de guardarse".into());
        }
        rename_no_replace(&old, &new).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                format!("Ya existe «{}»", new.display())
            } else {
                format!("No se pudo renombrar:\n{e}")
            }
        })?;
        t.doc.set_renamed_path(new.clone());
        self.settings.add_recent(&new);
        self.settings.save();
        self.ws.session_dirty = true;
        Ok(())
    }

    /// "Verificar con el archivo en disco" (SHA-256 of both).
    pub(super) fn start_verify(&mut self) {
        if self.ws.verify.is_some() {
            return;
        }
        let tab = &mut self.tabs[self.active];
        let Some(path) = tab.doc.path().map(Path::to_path_buf) else {
            self.set_message("El documento no tiene archivo");
            return;
        };
        let snap = tab.doc.snapshot();
        let (enc, bom) = (tab.doc.encoding(), tab.doc.has_bom());
        let name = tab.title();
        let Ok(handle) = std::thread::Builder::new()
            .name("myedit-verify".into())
            .spawn(move || {
                let disk = file_sha256(&path).map_err(|e| e.to_string())?;
                let mem = content_sha256(&snap, enc, bom);
                Ok((disk, mem))
            })
        else {
            return;
        };
        self.set_message(format!("Verificando «{name}» (SHA-256)…"));
        self.ws.verify = Some(VerifyJob { name, handle });
    }

    fn poll_verify(&mut self) {
        if !self
            .ws
            .verify
            .as_ref()
            .is_some_and(|j| j.handle.is_finished())
        {
            return;
        }
        let Some(j) = self.ws.verify.take() else {
            return;
        };
        let text = match j.handle.join() {
            Ok(Ok((disk, mem))) if disk == mem => format!(
                "«{}» coincide con el archivo en disco.\n\nSHA-256: {disk}",
                j.name
            ),
            Ok(Ok((disk, mem))) => format!(
                "«{}» NO coincide con el archivo en disco.\n\nEn disco: {disk}\nEn el editor (al guardarlo): {mem}",
                j.name
            ),
            Ok(Err(e)) => format!("No se pudo leer el archivo:\n{e}"),
            Err(_) => "La verificación falló".into(),
        };
        self.dialog = Some(Dialog::Notice(text));
    }

    /// Runs an external tool with the variables of the active document.
    pub(super) fn run_tool(&mut self, tool: &ExternalTool) {
        let tab = &mut self.tabs[self.active];
        let path = tab.doc.path().map(Path::to_path_buf);
        let sel = tab.ed.selection();
        let sel_text = if sel.end - sel.start <= 64 << 10 {
            tab.doc.text(sel).into_owned()
        } else {
            String::new()
        };
        let (line, col) = tab.ed.line_col(&tab.doc).unwrap_or((0, 0));
        let vars = ToolVars {
            path: path
                .as_ref()
                .map_or_else(String::new, |p| p.display().to_string()),
            dir: path
                .as_ref()
                .and_then(|p| p.parent())
                .map_or_else(String::new, |p| p.display().to_string()),
            file_name: path
                .as_ref()
                .and_then(|p| p.file_name())
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
            sel_text,
            line: line + 1,
            col: col + 1,
        };
        let mut cmd = std::process::Command::new(expand_vars(&tool.command, &vars));
        cmd.args(split_args(&tool.args).iter().map(|a| expand_vars(a, &vars)));
        let cwd = if tool.cwd.trim().is_empty() {
            path.as_ref()
                .and_then(|p| p.parent())
                .map(Path::to_path_buf)
        } else {
            Some(PathBuf::from(expand_vars(&tool.cwd, &vars)))
        };
        if let Some(d) = cwd {
            cmd.current_dir(d);
        }
        match cmd.spawn() {
            Ok(_) => self.set_message(format!("Ejecutando «{}»", tool.name)),
            Err(e) => self
                .errors
                .push_back(format!("No se pudo ejecutar «{}»:\n{e}", tool.name)),
        }
    }

    // ------------------------------------------------------------------
    // Clipboard and inserting
    // ------------------------------------------------------------------

    /// Inserts `text` at the selection(s) of the active tab.
    pub(super) fn insert_text(&mut self, text: &str) {
        self.sync_lock(self.active);
        super::app_commands::edit_with(self, |t, out| t.ed.paste(&mut t.doc, text, out));
        self.focus_editor = true;
    }

    pub(super) fn paste_transformed(&mut self, mode: PasteMode, text: &str) {
        match mode {
            PasteMode::Quoted => {
                let nl = self.tabs[self.active].doc.newline();
                let t: Vec<String> = text.lines().map(|l| format!("> {l}")).collect();
                self.insert_text(&t.join(nl));
            }
            PasteMode::SingleLine => {
                let t: Vec<&str> = text.lines().map(str::trim_end).collect();
                self.insert_text(&t.join(" "));
            }
            PasteMode::NewTab => {
                self.new_tab();
                self.insert_text(text);
            }
            PasteMode::NewQuoted => self.new_paste_quoted(text),
            PasteMode::NewMarkdown => self.new_paste_markdown(text),
            PasteMode::NewHtml => self.new_paste_html(text),
            PasteMode::SystemEncoding => self.paste_system_text(text),
        }
    }

    /// Asks for the clipboard; the paste event is transformed by `mode`.
    pub(super) fn request_paste(&mut self, ctx: &Context, mode: PasteMode) {
        self.ws.paste_mode = Some((mode, ctx.input(|i| i.time)));
        self.focus_editor = true;
        ctx.send_viewport_cmd(ViewportCommand::RequestPaste);
    }

    /// Paste history entry `i`.
    pub(super) fn paste_history(&mut self, i: usize) {
        match self.ws.clip.text(i).map(str::to_string) {
            Some(t) => self.insert_text(&t),
            None => self.set_message(
                "Esa entrada era demasiado grande y no se guardó completa en el historial",
            ),
        }
    }

    /// Prefixes each line of the selection with the sequence; with several
    /// carets each gets one number; otherwise inserts `count` lines.
    pub(super) fn insert_sequence(&mut self, seq: &crate::insert::Sequence, count: u64) {
        let tab = &mut self.tabs[self.active];
        let n_sel = tab.ed.selection_count();
        let nl = tab.doc.newline();
        if n_sel > 1 {
            let text = seq.lines(n_sel as u64, nl);
            self.insert_text(&text);
            return;
        }
        let sel = tab.ed.selection();
        let (Some(l0), Some(l1)) = (
            tab.doc.line_of_offset(sel.start),
            tab.doc.line_of_offset(sel.end),
        ) else {
            return;
        };
        if sel.is_empty() || l0 == l1 {
            let text = seq.lines(count.max(1), nl);
            self.insert_text(&text);
            return;
        }
        // The last line only counts if the selection reaches into it.
        let last = if tab.doc.offset_of_line(l1) == Some(sel.end) {
            l1 - 1
        } else {
            l1
        };
        if last - l0 > 1_000_000 {
            self.set_message("Demasiadas líneas seleccionadas (máximo 1 000 000)");
            return;
        }
        let edits: Vec<(Range<u64>, String)> = (l0..=last)
            .filter_map(|l| {
                let o = tab.doc.offset_of_line(l)?;
                Some((o..o, seq.item(l - l0)))
            })
            .collect();
        if let Some(r) = tab.lock_reason(false) {
            self.set_message(r);
            return;
        }
        let added: u64 = edits.iter().map(|e| e.1.len() as u64).sum();
        match tab.doc.apply_edits(&edits) {
            Ok(()) => {
                let start = edits.first().map_or(sel.start, |e| e.0.start);
                tab.ed.select(&mut tab.doc, start..sel.end + added);
                tab.clear_matches();
                self.editor_output(crate::editor::EditorOutput {
                    edited: true,
                    ..Default::default()
                });
            }
            Err(e) => self.set_message(crate::editor::edit_error_text(e)),
        }
    }

    /// "Insertar archivo…": the file's text at the caret.
    pub(super) fn insert_file(&mut self, path: &Path) {
        let size = fs::metadata(path).map_or(0, |m| m.len());
        if size > MAX_INSERT_FILE {
            self.errors.push_back(format!(
                "«{}» ocupa {}; solo se insertan archivos de hasta {}",
                path.display(),
                format::size(size),
                format::size(MAX_INSERT_FILE)
            ));
            return;
        }
        match fs::read(path) {
            Ok(bytes) => {
                let (enc, _, bom_len) = myedit_core::detect_encoding(&bytes);
                let body = &bytes[bom_len..];
                let text = match enc {
                    Encoding::Utf8 => String::from_utf8_lossy(body).into_owned(),
                    Encoding::Utf16Le => myedit_core::encoding_rs::UTF_16LE
                        .decode_without_bom_handling(body)
                        .0
                        .into_owned(),
                    Encoding::Utf16Be => myedit_core::encoding_rs::UTF_16BE
                        .decode_without_bom_handling(body)
                        .0
                        .into_owned(),
                    Encoding::Windows1252 => myedit_core::encoding_rs::WINDOWS_1252
                        .decode_without_bom_handling(body)
                        .0
                        .into_owned(),
                    Encoding::Utf7 | Encoding::Other(_) => enc.decode_all(body),
                };
                self.insert_text(&text);
            }
            Err(e) => self
                .errors
                .push_back(format!("No se pudo leer «{}»:\n{e}", path.display())),
        }
    }

    /// New untitled tab with `text` (templates).
    pub(super) fn new_tab_with(&mut self, text: &str) {
        self.new_tab();
        if !text.is_empty() {
            let t = &mut self.tabs[self.active];
            let le = myedit_core::LineEnding::detect_in(text.as_bytes());
            t.doc.set_line_ending(le);
            self.insert_text(text);
            let t = &mut self.tabs[self.active];
            t.ed.set_caret(&mut t.doc, 0, false);
        }
    }

    // ------------------------------------------------------------------
    // Workspaces
    // ------------------------------------------------------------------

    pub(super) fn save_workspace(&mut self, path: &Path) {
        let (mut tabs, active) = self.session_tabs();
        tabs.retain(|t| t.path.is_some());
        for t in &mut tabs {
            t.recovery = None;
        }
        let s = SessionFile {
            version: 1,
            clean_exit: true,
            active: active.min(tabs.len().saturating_sub(1)),
            tabs,
        };
        match serde_json::to_vec_pretty(&s)
            .map_err(std::io::Error::other)
            .and_then(|j| fs::write(path, j))
        {
            Ok(()) => {
                self.settings.workspace.add_recent_workspace(path);
                self.settings.save();
                self.set_message(format!(
                    "Espacio de trabajo guardado ({} archivos)",
                    s.tabs.len()
                ));
            }
            Err(e) => self
                .errors
                .push_back(format!("No se pudo guardar «{}»:\n{e}", path.display())),
        }
    }

    pub(super) fn open_workspace(&mut self, path: &Path) {
        let s: SessionFile = match fs::read(path)
            .map_err(|e| e.to_string())
            .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
        {
            Ok(s) => s,
            Err(e) => {
                self.errors.push_back(format!(
                    "No se pudo abrir el espacio de trabajo «{}»:\n{e}",
                    path.display()
                ));
                return;
            }
        };
        let mut active = None;
        // One question for all its files on other computers.
        let mut foreign = None;
        for (i, t) in s.tabs.iter().enumerate() {
            let Some(p) = &t.path else { continue };
            if self.is_foreign(p)
                && myedit_lsp::remote::leaves_share(p, path)
                && !*foreign.get_or_insert_with(|| self.confirm_foreign(p))
            {
                continue;
            }
            let enc = t.open_encoding.as_deref().and_then(encoding_by_name);
            if !self.open_path_with(p.clone(), enc) {
                continue;
            }
            let tab = &mut self.tabs[self.active];
            tab.ws.pinned |= t.pinned;
            tab.ws.read_only |= t.read_only;
            tab.ws.view = Some((t.anchor, t.caret, t.top_line));
            if i == s.active {
                active = Some(tab.id);
            }
        }
        self.sort_pinned_first();
        if let Some(i) = active.and_then(|id| self.tab_index(id)) {
            self.active = i;
        }
        self.settings.workspace.add_recent_workspace(path);
        self.settings.save();
        self.ws.session_dirty = true;
    }
}

/// Close variants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CloseWhich {
    All,
    Others,
    Right,
    Left,
    Unmodified,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TabSort {
    Name,
    Type,
    Modified,
    Path,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_warnings_detect_problems() {
        assert!(open_warnings(b"hola\r\nadios\r\n", true).is_empty());
        let w = open_warnings(b"a\0b\n", true);
        assert_eq!(w.len(), 1);
        assert!(w[0].contains("NUL"));
        assert!(open_warnings(b"a\xffb", true)[0].contains("UTF-8"));
        // A character cut at the end of a partial sample is fine.
        assert!(open_warnings("aé".as_bytes().split_at(2).0, false).is_empty());
        assert!(open_warnings(b"a\r\nb\nc", true)[0].contains("mezcla"));
        assert!(open_warnings(b"a\rb\rc", true).is_empty());
    }

    #[test]
    fn tool_arguments_and_variables() {
        assert_eq!(
            split_args(r#"-n "$(Path)" --x  "" y"#),
            ["-n", "$(Path)", "--x", "", "y"]
        );
        let v = ToolVars {
            path: r"C:\a b\c.txt".into(),
            dir: r"C:\a b".into(),
            file_name: "c.txt".into(),
            sel_text: "sel".into(),
            line: 3,
            col: 9,
        };
        assert_eq!(
            expand_vars("$(FileName):$(Line):$(Col) [$(SelText)] $(Dir)", &v),
            r"c.txt:3:9 [sel] C:\a b"
        );
    }

    #[test]
    fn backup_names() {
        let t = Path::new("/d/notas.txt");
        assert_eq!(backup_path(t, BackupMode::Off, None, "x"), None);
        assert_eq!(
            backup_path(t, BackupMode::SameFolder, None, "x"),
            Some(PathBuf::from("/d/notas.txt.bak"))
        );
        assert_eq!(
            backup_path(
                t,
                BackupMode::Folder,
                Some(Path::new("/b")),
                "2026-01-02T030405"
            ),
            Some(PathBuf::from("/b/notas.txt.2026-01-02T030405.bak"))
        );
        assert_eq!(backup_path(t, BackupMode::Folder, None, "x"), None);
    }

    #[test]
    fn content_hash_matches_saved_bytes() {
        use myedit_core::Document;
        use sha2::{Digest, Sha256};
        let mut d = Document::from_text("añb€\r\nz");
        let snap = d.snapshot();
        let utf8 = content_sha256(&snap, Encoding::Utf8, false);
        assert_eq!(
            utf8,
            format!("{:x}", Sha256::digest("añb€\r\nz".as_bytes()))
        );
        let bom = content_sha256(&snap, Encoding::Utf8, true);
        let mut v = vec![0xEF, 0xBB, 0xBF];
        v.extend_from_slice("añb€\r\nz".as_bytes());
        assert_eq!(bom, format!("{:x}", Sha256::digest(&v)));
        let le: Vec<u8> = "añb€\r\nz"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        assert_eq!(
            content_sha256(&snap, Encoding::Utf16Le, false),
            format!("{:x}", Sha256::digest(&le))
        );
        let w = content_sha256(&snap, Encoding::Windows1252, false);
        let enc = myedit_core::encoding_rs::WINDOWS_1252.encode("añb€\r\nz").0;
        assert_eq!(w, format!("{:x}", Sha256::digest(&enc)));
    }

    // ------------------------------------------------------------------
    // Session / recovery regressions (0.5.0 review). Each test runs an
    // app on its own settings + session folders (never the user's).
    // ------------------------------------------------------------------

    struct TestApp {
        app: MyEditApp,
        ctx: Context,
        root: PathBuf,
    }

    impl Drop for TestApp {
        fn drop(&mut self) {
            self.app.tabs.clear();
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn test_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "myedit-ws-{name}-{}-{}",
            std::process::id(),
            crate::insert::uuid_v4()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("session")).unwrap();
        fs::create_dir_all(root.join("files")).unwrap();
        session::set_test_root(&root);
        root
    }

    fn start(root: PathBuf) -> TestApp {
        session::set_test_root(&root);
        let ctx = Context::default();
        let ep = Endpoint::named(&format!("ut-{}", crate::insert::uuid_v4()));
        let app = MyEditApp::new(&ctx, Launch::default(), ep);
        assert!(app.ws.primary);
        TestApp { app, ctx, root }
    }

    fn sdir(t: &TestApp) -> PathBuf {
        t.root.join("session")
    }

    fn wait_loaded(t: &mut TestApp) {
        for _ in 0..2000 {
            let mut busy = false;
            for tab in &mut t.app.tabs {
                tab.doc.poll();
                busy |= tab.doc.is_saving()
                    || !matches!(
                        tab.doc.load_state(),
                        LoadState::Ready | LoadState::Failed(_)
                    );
            }
            if !busy {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("documents not ready");
    }

    fn text_of(tab: &Tab) -> String {
        String::from_utf8_lossy(&tab.doc.bytes(0..tab.doc.byte_len())).into_owned()
    }

    /// H2: an exit recovery write that fails is not a kept change: the tab
    /// becomes non-recoverable (closing asks), and a failed background
    /// write is retried.
    #[test]
    fn failed_recovery_writes_are_not_trusted() {
        let root = test_root("h2");
        let mut t = start(root);
        t.app.new_tab();
        let i = t.app.active;
        t.app.tabs[i].doc.insert(0, "sin guardar").unwrap();
        let (id, uid) = (t.app.tabs[i].id, t.app.tabs[i].ws.uid.clone());
        // The recovery file name is taken by a folder: the write fails.
        fs::create_dir_all(sdir(&t).join(format!("{uid}.rec"))).unwrap();
        // Background write: failure reported, `written` reset for a retry.
        t.app.ws_autosave(1e9, false);
        t.app.ws.saver.wait();
        t.app.poll_saver_results();
        assert_eq!(t.app.tabs[i].ws.written, None);
        // Exit: the tab is reported and no longer recoverable.
        assert!(MyEditApp::recoverable(&t.app.tabs[i]));
        let failed = t.app.ws_exit_save();
        assert_eq!(failed, vec![id]);
        assert!(!MyEditApp::recoverable(&t.app.tabs[i]));
        let s = SessionFile::load(&sdir(&t)).unwrap();
        assert!(s.tabs.iter().all(|x| x.recovery.is_none()));
        // Once it can be written, the next exit keeps it.
        fs::remove_dir_all(sdir(&t).join(format!("{uid}.rec"))).unwrap();
        t.app.tabs[i].doc.insert(0, "+").unwrap();
        assert!(t.app.ws_exit_save().is_empty());
        assert!(sdir(&t).join(format!("{uid}.rec")).is_file());
    }

    /// Frames keep running after the exit save until the window closes: a
    /// due autosave (timer, urgent tab, session change) must not overwrite
    /// the clean session file or its recovery files.
    #[test]
    fn autosave_after_exit_save_keeps_the_clean_session() {
        let root = test_root("exitclean");
        let mut t = start(root);
        t.app.new_tab();
        let i = t.app.active;
        t.app.tabs[i].doc.insert(0, "sin guardar").unwrap();
        let uid = t.app.tabs[i].ws.uid.clone();
        assert!(t.app.ws_exit_save().is_empty());
        // What the close flow does after a successful exit save.
        t.app.ws.exit_saved = true;
        assert!(SessionFile::load(&sdir(&t)).unwrap().clean_exit);
        let rec = sdir(&t).join(format!("{uid}.rec"));
        let before = fs::read(&rec).unwrap();
        // Everything due at once: new edit, urgent rewrite, session change.
        t.app.tabs[i].doc.insert(0, "+").unwrap();
        t.app.tabs[i].ws.rec_urgent = true;
        t.app.ws.session_dirty = true;
        t.app.ws.session_now = true;
        t.app.ws_autosave(1e9, false);
        t.app.ws.saver.wait();
        t.app.ws_autosave(2e9, false);
        t.app.ws.saver.wait();
        assert!(
            SessionFile::load(&sdir(&t)).unwrap().clean_exit,
            "session overwritten after the exit save"
        );
        assert_eq!(
            fs::read(&rec).unwrap(),
            before,
            "recovery rewritten after exit"
        );
    }

    /// H3: the recovery of a tab whose file cannot be opened is never
    /// deleted: a full-text one opens untitled, a delta is kept aside.
    #[test]
    fn recovery_of_unopenable_files_is_kept() {
        let root = test_root("h3");
        let dir = root.join("session");
        let gone = root.join("files").join("borrado.txt");
        let gone2 = root.join("files").join("borrado2.txt");
        // Full text (a file that could not serve as base).
        let full = RecoveryHeader {
            path: Some(gone.clone()),
            ..Default::default()
        };
        session::write_recovery(&dir.join("aaa.rec"), &full, &EditDelta::from_text(b"texto"))
            .unwrap();
        // A delta against the (now missing) file.
        let delta = EditDelta {
            segments: vec![myedit_core::DeltaSeg::Original { start: 0, len: 3 }],
            added: Vec::new(),
            original_len: Some(3),
        };
        let dh = RecoveryHeader {
            path: Some(gone2.clone()),
            ..Default::default()
        };
        session::write_recovery(&dir.join("bbb.rec"), &dh, &delta).unwrap();
        SessionFile {
            version: 1,
            clean_exit: false,
            active: 0,
            tabs: vec![
                TabState {
                    path: Some(gone),
                    recovery: Some("aaa.rec".into()),
                    ..Default::default()
                },
                TabState {
                    path: Some(gone2),
                    recovery: Some("bbb.rec".into()),
                    ..Default::default()
                },
            ],
        }
        .save(&dir)
        .unwrap();
        let mut t = start(root);
        let restored = t.app.tabs.iter().find(|x| text_of(x) == "texto");
        let restored = restored.expect("full text opened untitled");
        assert!(restored.doc.is_dirty() && restored.doc.path().is_none());
        assert!(dir.join("bbb.rec.pendiente").is_file());
        // Autosave and exit never delete them.
        t.app.ws_autosave(1e9, true);
        t.app.ws_exit_save();
        assert!(dir.join("bbb.rec.pendiente").is_file());
        assert!(dir.join("aaa.rec").is_file(), "the untitled tab keeps it");
    }

    /// Starts the app on a saved session with these tabs.
    fn start_with(name: &str, tabs: impl Fn(&Path) -> Vec<TabState>) -> TestApp {
        let root = test_root(name);
        SessionFile {
            version: 1,
            clean_exit: true,
            active: 0,
            tabs: tabs(&root),
        }
        .save(&root.join("session"))
        .unwrap();
        start(root)
    }

    fn assert_one_empty_tab(t: &TestApp) {
        assert_eq!(t.app.tabs.len(), 1);
        assert_eq!(t.app.active, 0);
        assert!(t.app.tabs[0].is_pristine());
    }

    /// A session saved with only an empty untitled tab lists no tabs.
    #[test]
    fn session_without_tabs_starts_empty() {
        let t = start_with("notabs", |_| Vec::new());
        assert_one_empty_tab(&t);
        assert!(t.app.errors.is_empty());
    }

    /// Every file of the session is gone (deleted, unplugged drive...).
    #[test]
    fn session_with_all_files_missing_starts_empty() {
        let t = start_with("allgone", |root| {
            let gone = |n: &str| Some(root.join("files").join(n));
            vec![
                TabState {
                    path: gone("a.txt"),
                    ..Default::default()
                },
                TabState {
                    path: gone("b.txt"),
                    pinned: true,
                    group: 1,
                    ..Default::default()
                },
                TabState {
                    path: gone("rango.txt"),
                    range: Some(Default::default()),
                    ..Default::default()
                },
            ]
        });
        assert_one_empty_tab(&t);
        assert!(t.app.errors.len() >= 3, "each missing file is reported");
    }

    /// The only tab's file is gone and its unsaved changes cannot be
    /// applied: they are kept aside and the window still opens.
    #[test]
    fn session_with_only_a_refused_recovery_starts_empty() {
        let t = start_with("onlydelta", |root| {
            let path = Some(root.join("files").join("borrado.txt"));
            let delta = EditDelta {
                segments: vec![myedit_core::DeltaSeg::Original { start: 0, len: 3 }],
                added: Vec::new(),
                original_len: Some(3),
            };
            let h = RecoveryHeader {
                path: path.clone(),
                ..Default::default()
            };
            session::write_recovery(&root.join("session").join("ccc.rec"), &h, &delta).unwrap();
            vec![TabState {
                path,
                recovery: Some("ccc.rec".into()),
                ..Default::default()
            }]
        });
        assert_one_empty_tab(&t);
        assert!(sdir(&t).join("ccc.rec.pendiente").is_file());
    }

    /// H4: file autosave never runs as part of closing.
    #[test]
    fn closing_does_not_autosave_files() {
        let root = test_root("h4");
        let f = root.join("files").join("a.txt");
        fs::write(&f, "original\n").unwrap();
        let mut t = start(root);
        t.app.settings.workspace.autosave_files = true;
        assert!(t.app.open_path_with(f.clone(), None));
        wait_loaded(&mut t);
        let i = t.app.active;
        t.app.tabs[i].doc.insert(0, "editado ").unwrap();
        t.app.ws.next_file_autosave = 1.0;
        t.app.exiting = true;
        t.app.ws_autosave(f64::MAX, true);
        assert!(t.app.ws_exit_save().is_empty());
        wait_loaded(&mut t);
        assert_eq!(fs::read_to_string(&f).unwrap(), "original\n");
        assert!(t.app.tabs[i].doc.is_dirty());
    }

    /// M3: a tab opened as raw bytes comes back as raw bytes.
    #[test]
    fn binary_tabs_are_restored_binary() {
        let root = test_root("m3");
        let f = root.join("files").join("b.txt");
        fs::write(&f, "solo texto\n").unwrap();
        let mut t = start(root.clone());
        t.app.open_path_as(f.clone(), Some(true));
        wait_loaded(&mut t);
        assert!(t.app.tabs[t.app.active].doc.is_binary());
        assert!(t.app.ws_exit_save().is_empty());
        let s = SessionFile::load(&root.join("session")).unwrap();
        assert!(s.tabs.iter().any(|x| x.binary));
        drop(t);
        fs::create_dir_all(root.join("session")).unwrap();
        fs::create_dir_all(root.join("files")).unwrap();
        fs::write(&f, "solo texto\n").unwrap();
        s.save(&root.join("session")).unwrap();
        let mut t = start(root);
        wait_loaded(&mut t);
        let tab = t.app.tabs.iter().find(|x| x.doc.path().is_some()).unwrap();
        assert!(tab.doc.is_binary(), "reopened as binary");
    }

    /// M4: a failing automatic reload is not retried every frame.
    #[test]
    fn failed_auto_reload_is_not_retried() {
        let root = test_root("m4");
        let f = root.join("files").join("c.txt");
        fs::write(&f, "uno\n").unwrap();
        let mut t = start(root);
        t.app.settings.workspace.auto_reload = true;
        assert!(t.app.open_path_with(f.clone(), None));
        wait_loaded(&mut t);
        fs::remove_file(&f).unwrap();
        let i = t.app.active;
        t.app.tabs[i].check_external();
        assert!(t.app.tabs[i].ext_changed);
        t.app.errors.clear();
        let ctx = t.ctx.clone();
        for _ in 0..5 {
            t.app.ws_poll_tabs(&ctx, 0.0);
        }
        assert_eq!(t.app.errors.len(), 1, "one failure, no retry loop");
    }

    /// L5 + M5: a save makes the session drop its recovery reference at
    /// once, and the backup is made by the save itself.
    #[test]
    fn save_updates_session_and_backs_up_in_the_worker() {
        let root = test_root("l5");
        let f = root.join("files").join("d.txt");
        fs::write(&f, "antes\n").unwrap();
        let mut t = start(root.clone());
        t.app.settings.workspace.backup = BackupMode::SameFolder;
        assert!(t.app.open_path_with(f.clone(), None));
        wait_loaded(&mut t);
        let i = t.app.active;
        t.app.tabs[i].doc.insert(0, "x").unwrap();
        t.app.ws_autosave(1e9, true);
        let uid = t.app.tabs[i].ws.uid.clone();
        let referenced = |root: &Path| {
            SessionFile::load(&root.join("session"))
                .unwrap()
                .tabs
                .iter()
                .any(|x| x.recovery.as_deref() == Some(&format!("{uid}.rec")))
        };
        assert!(referenced(&root));
        t.app.save_tab(i, false);
        let ctx = t.ctx.clone();
        for _ in 0..2000 {
            t.app.poll_documents(&ctx, 0.0);
            if !t.app.tabs[i].doc.is_saving() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!t.app.tabs[i].doc.is_dirty());
        // Not due by the timer: written because of the save.
        t.app.ws.next_autosave = f64::MAX;
        t.app.ws_autosave(0.0, false);
        assert!(!referenced(&root));
        let bak = root.join("files").join("d.txt.bak");
        assert_eq!(fs::read_to_string(bak).unwrap(), "antes\n");
    }

    /// M7: an in-place save records its staged copy first; a crash while
    /// copying restores that content at the next start.
    #[test]
    fn interrupted_in_place_save_is_restored_from_its_staged_copy() {
        let root = test_root("m7");
        let f = root.join("files").join("e.txt");
        fs::write(&f, "viejo\n").unwrap();
        let mut t = start(root.clone());
        assert!(t.app.open_path_with(f.clone(), None));
        wait_loaded(&mut t);
        let i = t.app.active;
        t.app.tabs[i].doc.insert(0, "nuevo ").unwrap();
        t.app.set_staged_hook(i);
        let uid = t.app.tabs[i].ws.uid.clone();
        t.app.tabs[i]
            .doc
            .save_blocking_with(myedit_core::SaveOptions {
                method: myedit_core::SaveMethod::InPlace,
                ..Default::default()
            })
            .unwrap();
        let rec = root.join("session").join(format!("{uid}.rec"));
        let h = session::read_recovery_header(&rec).unwrap();
        assert!(h.staged.is_some());
        assert_eq!(h.path.as_deref().and_then(Path::file_name), f.file_name());
        let ctx = t.ctx.clone();
        t.app.ws_poll_tabs(&ctx, 0.0);
        assert!(
            !t.app.tabs[i].ws.staged_rec,
            "save over: normal recovery again"
        );
        drop(t);

        // Simulated crash mid-copy: half-written file, staged copy kept.
        fs::create_dir_all(root.join("session")).unwrap();
        fs::create_dir_all(root.join("files")).unwrap();
        fs::write(&f, "nue").unwrap();
        let staged = root.join("files").join(".myedit-1-77.tmp");
        fs::write(&staged, "nuevo viejo\n").unwrap();
        let h = RecoveryHeader {
            path: Some(f.clone()),
            staged: Some(staged.clone()),
            encoding: Some("UTF-8".into()),
            ..Default::default()
        };
        session::write_staged_recovery(
            &RecGate::default(),
            1,
            &root.join("session").join("s1.rec"),
            &h,
        )
        .unwrap();
        assert_eq!(
            session::referenced_staged_files(&root.join("session")),
            vec![staged.clone()]
        );
        SessionFile {
            version: 1,
            clean_exit: false,
            active: 0,
            tabs: vec![TabState {
                path: Some(f.clone()),
                recovery: Some("s1.rec".into()),
                ..Default::default()
            }],
        }
        .save(&root.join("session"))
        .unwrap();
        let mut t = start(root);
        wait_loaded(&mut t);
        let tab = t
            .app
            .tabs
            .iter()
            .find(|x| x.doc.path().is_some())
            .expect("restored");
        assert_eq!(text_of(tab), "nuevo viejo\n");
        assert!(tab.doc.is_dirty());
        assert_eq!(tab.doc.path().and_then(Path::file_name), f.file_name());
    }

    /// L1: encoding / BOM / line ending conversions refuse binary tabs.
    #[test]
    fn binary_tabs_refuse_conversions() {
        let root = test_root("l1");
        let f = root.join("files").join("x.bin");
        fs::write(&f, b"a\r\nb\x00\xff\r\n").unwrap();
        let mut t = start(root);
        t.app.open_path_as(f.clone(), Some(true));
        wait_loaded(&mut t);
        let i = t.app.active;
        let before = t.app.tabs[i]
            .doc
            .bytes(0..t.app.tabs[i].doc.byte_len())
            .into_owned();
        t.app.convert_eol(LineEnding::Lf);
        t.app.convert_encoding(Encoding::Utf16Le);
        t.app.toggle_bom();
        let d = &t.app.tabs[i].doc;
        assert_eq!(d.bytes(0..d.byte_len()).into_owned(), before);
        assert_eq!(d.encoding(), Encoding::Utf8);
        assert!(!d.has_bom());
        assert!(t.app.ws.eol_job.is_none());
    }

    /// L3: renaming never replaces another file (even one appearing after
    /// the check); a change of case only is a rename of the same file.
    #[test]
    fn rename_never_replaces_and_allows_case_changes() {
        let root = test_root("l3");
        let f = root.join("files").join("uno.txt");
        let other = root.join("files").join("dos.txt");
        fs::write(&f, "uno").unwrap();
        fs::write(&other, "dos").unwrap();
        let e = rename_no_replace(&f, &other).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&other).unwrap(), "dos");
        assert_eq!(fs::read_to_string(&f).unwrap(), "uno");
        let mut t = start(root.clone());
        assert!(t.app.open_path_with(f.clone(), None));
        wait_loaded(&mut t);
        let i = t.app.active;
        assert!(t.app.rename_file(i, "dos.txt").is_err());
        assert_eq!(fs::read_to_string(&other).unwrap(), "dos");
        // Change of case only.
        t.app.rename_file(i, "UNO.txt").unwrap();
        let names: Vec<String> = fs::read_dir(root.join("files"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"UNO.txt".to_string()), "{names:?}");
        assert_eq!(
            t.app.tabs[i].doc.path().and_then(Path::file_name),
            Some(std::ffi::OsStr::new("UNO.txt"))
        );
        assert_eq!(
            fs::read_to_string(root.join("files").join("UNO.txt")).unwrap(),
            "uno"
        );
    }

    /// L4: while closing, other launches are refused (they open their own
    /// window); one accepted just before is opened and cancels the quit.
    #[test]
    fn launches_during_closing_are_never_lost() {
        let root = test_root("l4");
        let f = root.join("files").join("lanzado.txt");
        fs::write(&f, "x").unwrap();
        let mut t = start(root);
        let ep = t.app.ws.endpoint.clone();
        let launch = Launch {
            files: vec![crate::instance::FileArg {
                path: f.clone(),
                ..Default::default()
            }],
            ..Default::default()
        };
        // Accepted before closing began, picked up by the close flow.
        crate::instance::forward(&ep, &launch).unwrap();
        t.app.exiting = true;
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while !t.app.ws_take_forwarded() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!t.app.exiting, "quit cancelled");
        assert!(t
            .app
            .tabs
            .iter()
            .any(|x| x.doc.path().and_then(Path::file_name) == f.file_name()));
        // Closing: refused, so the other launch opens its own window.
        t.app.exiting = true;
        t.app.ws_set_closing(true);
        assert!(crate::instance::forward(&ep, &launch).is_err());
    }

    /// L4: a launch accepted at the last moment (queued, never picked up
    /// by the close flow) is not lost when the window goes away: on_exit
    /// opens it in a new window.
    #[test]
    fn launch_accepted_at_exit_is_relaunched() {
        let root = test_root("l4-exit");
        let f = root.join("files").join("tarde.txt");
        fs::write(&f, "x").unwrap();
        let mut t = start(root);
        let ep = t.app.ws.endpoint.clone();
        let launch = Launch {
            files: vec![crate::instance::FileArg {
                path: f.clone(),
                line: Some(2),
                ..Default::default()
            }],
            ..Default::default()
        };
        crate::instance::RELAUNCHED.with(|r| r.borrow_mut().clear());
        // `Ok` only once it is in the window's queue.
        crate::instance::forward(&ep, &launch).unwrap();
        t.app.ws_on_exit();
        let got = crate::instance::RELAUNCHED.with(|r| r.borrow_mut().split_off(0));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].files, launch.files);
        // From now on refused: the client opens its own window.
        assert!(crate::instance::forward(&ep, &launch).is_err());
        assert!(t.app.ws.server.as_ref().unwrap().try_recv().is_none());
    }

    // ------------------------------------------------------------------
    // Recovery release blockers (adversarial reproducers, kept as
    // regression tests).
    // ------------------------------------------------------------------

    /// Copies the files (not folders) of `from` into `to`.
    fn copy_dir(from: &Path, to: &Path) {
        fs::create_dir_all(to).unwrap();
        for e in fs::read_dir(from).unwrap().flatten() {
            if e.file_type().unwrap().is_file() {
                fs::copy(e.path(), to.join(e.file_name())).unwrap();
            }
        }
    }

    /// Another program replaces `f` (temp file + rename, as editors do;
    /// delete + rename where replacing is refused).
    fn external_replace(f: &Path, text: &str) {
        let tmp = f.with_extension("ext.tmp");
        fs::write(&tmp, text).unwrap();
        if fs::rename(&tmp, f).is_err() {
            fs::remove_file(f).unwrap();
            fs::rename(&tmp, f).unwrap();
        }
    }

    /// Restarts the app on `root` after a run whose session folder was
    /// saved in `keep` (the previous app instance cleans its root on drop).
    fn restart_with(root: &Path, keep: &Path, files: &[(&Path, &[u8])]) -> TestApp {
        fs::create_dir_all(root.join("files")).unwrap();
        for (f, bytes) in files {
            fs::write(f, bytes).unwrap();
        }
        copy_dir(keep, &root.join("session"));
        start(root.to_path_buf())
    }

    /// ADV-A: a delta recovery written while the file was unchanged must be
    /// rewritten (full text) once the file is replaced on disk, even if the
    /// document did not change since: hot exit then restarts with the edits
    /// on top of nothing stale.
    #[test]
    fn external_change_after_delta_write_rewrites_full_text_and_keeps_edits() {
        let root = test_root("advA");
        let f = root.join("files").join("a.txt");
        fs::write(&f, "uno dos tres\n").unwrap();
        let mut t = start(root.clone());
        assert!(t.app.open_path_with(f.clone(), None));
        wait_loaded(&mut t);
        let i = t.app.active;
        t.app.tabs[i].doc.insert(0, "EDITADO ").unwrap();
        assert!(t.app.tabs[i].doc.delta_base_is_file());
        t.app.ws_autosave(1e9, true);
        let uid = t.app.tabs[i].ws.uid.clone();
        let rec = sdir(&t).join(format!("{uid}.rec"));
        let (h0, _) = read_recovery(&rec).unwrap();
        assert!(h0.fingerprint.is_some(), "delta against the file");
        // Another program rewrites the file (different size).
        std::thread::sleep(std::time::Duration::from_millis(20));
        external_replace(&f, "otro contenido distinto\n");
        t.app.tabs[i].check_external();
        assert!(t.app.tabs[i].ws.rec_urgent, "detector asks for a rewrite");
        // Hot exit.
        assert!(
            t.app.ws_exit_save().is_empty(),
            "exit claims the changes are kept"
        );
        let (h, _) = read_recovery(&rec).unwrap();
        assert!(
            h.is_full_text() || session::check_source(&h).is_ok(),
            "recovery file references a base that no longer exists: {h:?}"
        );
        // Full restart: the user sees the edits.
        let keep = std::env::temp_dir().join(format!("advA-keep-{}", crate::insert::uuid_v4()));
        copy_dir(&sdir(&t), &keep);
        drop(t);
        let mut t = restart_with(&root, &keep, &[(&f, b"otro contenido distinto\n")]);
        let _ = fs::remove_dir_all(&keep);
        wait_loaded(&mut t);
        let ctx = t.ctx.clone();
        t.app.ws_poll_tabs(&ctx, 0.0);
        let txt = t
            .app
            .tabs
            .iter()
            .find(|x| x.doc.path().is_some())
            .map(text_of)
            .unwrap_or_default();
        assert_eq!(txt, "EDITADO uno dos tres\n", "edits lost after restart");
        assert!(t.app.errors.is_empty(), "{:?}", t.app.errors);
    }

    /// ADV-A/B after "Recargar": a delta written against the old file is
    /// never applied to the reloaded one; new edits made after the reload
    /// are written against the new file and survive a restart.
    #[test]
    fn reload_after_external_change_tracks_the_new_base() {
        let root = test_root("advR");
        let f = root.join("files").join("r.txt");
        fs::write(&f, "viejo contenido\n").unwrap();
        let mut t = start(root.clone());
        assert!(t.app.open_path_with(f.clone(), None));
        wait_loaded(&mut t);
        let i = t.app.active;
        t.app.tabs[i].doc.insert(0, "A ").unwrap();
        t.app.ws_autosave(1e9, true);
        let uid = t.app.tabs[i].ws.uid.clone();
        let rec = sdir(&t).join(format!("{uid}.rec"));
        assert!(read_recovery(&rec).unwrap().0.fingerprint.is_some());
        std::thread::sleep(std::time::Duration::from_millis(20));
        external_replace(&f, "contenido nuevo y mas largo\n");
        t.app.tabs[i].check_external();
        assert!(t.app.reload_tab(i));
        wait_loaded(&mut t);
        t.app.tabs[i].doc.insert(0, "B ").unwrap();
        assert!(t.app.ws_exit_save().is_empty());
        let (h, _) = read_recovery(&rec).unwrap();
        assert!(
            h.is_full_text() || session::check_source(&h).is_ok(),
            "recovery file references a base that no longer exists: {h:?}"
        );
        let keep = std::env::temp_dir().join(format!("advR-keep-{}", crate::insert::uuid_v4()));
        copy_dir(&sdir(&t), &keep);
        let mtime = fs::metadata(&f).unwrap().modified().unwrap();
        drop(t);
        // Same file as before the restart (content and mtime): the delta
        // written after the reload applies to it.
        fs::create_dir_all(root.join("files")).unwrap();
        fs::write(&f, b"contenido nuevo y mas largo\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&f)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        let mut t = restart_with(&root, &keep, &[]);
        let _ = fs::remove_dir_all(&keep);
        wait_loaded(&mut t);
        let ctx = t.ctx.clone();
        t.app.ws_poll_tabs(&ctx, 0.0);
        let txt = t
            .app
            .tabs
            .iter()
            .find(|x| x.doc.path().is_some())
            .map(text_of)
            .unwrap_or_default();
        assert_eq!(txt, "B contenido nuevo y mas largo\n");
        assert!(t.app.errors.is_empty(), "{:?}", t.app.errors);
    }

    /// ADV-B: crash without exit save: the periodic autosave after an
    /// external change (no new edit) must not leave a delta whose base is
    /// gone.
    #[test]
    fn periodic_autosave_after_external_change_drops_stale_delta() {
        let root = test_root("advB");
        let f = root.join("files").join("b.txt");
        fs::write(&f, "linea\n").unwrap();
        let mut t = start(root.clone());
        assert!(t.app.open_path_with(f.clone(), None));
        wait_loaded(&mut t);
        let i = t.app.active;
        t.app.tabs[i].doc.insert(0, "Z").unwrap();
        t.app.ws_autosave(1e9, true);
        let uid = t.app.tabs[i].ws.uid.clone();
        let rec = sdir(&t).join(format!("{uid}.rec"));
        assert!(read_recovery(&rec).unwrap().0.fingerprint.is_some());
        std::thread::sleep(std::time::Duration::from_millis(20));
        external_replace(&f, "cambiado fuera\n");
        // No check_external: the autosave itself must notice.
        t.app.ws_autosave(2e9, true);
        let (h, delta) = read_recovery(&rec).unwrap();
        assert!(
            h.is_full_text() || session::check_source(&h).is_ok(),
            "periodic autosave left a stale-base delta after the file changed"
        );
        let mut back = myedit_core::Document::new();
        apply_recovery(&mut back, &h, &delta).unwrap();
        assert_eq!(back.bytes(0..back.byte_len()).as_ref(), b"Zlinea\n");
    }

    /// ADV-C: a restored tab whose recovered changes are still pending (its
    /// file is still transcoding) counts as unsaved: closing it asks, every
    /// close filter keeps it, and the recovery file survives until the user
    /// explicitly discards it.
    #[test]
    fn closing_tab_with_pending_recovery_asks_and_keeps_rec() {
        let root = test_root("advC");
        let f = root.join("files").join("u16.txt");
        let mut bytes = vec![0xFF, 0xFE];
        let line: Vec<u8> = "linea de texto utf16\r\n"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        while bytes.len() < (18 << 20) {
            bytes.extend_from_slice(&line);
        }
        fs::write(&f, &bytes).unwrap();
        let mut t = start(root.clone());
        assert!(t.app.open_path_with(f.clone(), None));
        wait_loaded(&mut t);
        let i = t.app.active;
        t.app.tabs[i].doc.insert(0, "CAMBIO ").unwrap();
        assert!(t.app.ws_exit_save().is_empty());
        let keep = std::env::temp_dir().join(format!("advC-keep-{}", crate::insert::uuid_v4()));
        copy_dir(&sdir(&t), &keep);
        drop(t);
        let mut t = restart_with(&root, &keep, &[(&f, &bytes)]);
        let _ = fs::remove_dir_all(&keep);
        let i = t
            .app
            .tabs
            .iter()
            .position(|x| x.doc.path().is_some())
            .unwrap();
        let uid = t.app.tabs[i].ws.uid.clone();
        let rec = root.join("session").join(format!("{uid}.rec"));
        assert!(rec.is_file());
        // Recovered changes are applied only by `ws_poll_tabs` (a frame),
        // which this test never runs: the recovery stays pending
        // throughout, however fast the file loads.
        assert!(
            t.app.tabs[i].ws.pending.is_some(),
            "restart must leave the recovery pending"
        );
        assert!(!t.app.tabs[i].doc.is_dirty(), "nothing applied yet");
        assert!(t.app.tabs[i].has_unsaved());
        let id = t.app.tabs[i].id;
        assert!(
            !t.app.tabs_to_close(i, CloseWhich::Unmodified).contains(&id),
            "\"close unmodified\" must keep a tab with pending changes"
        );
        t.app.request_close(i);
        assert!(
            matches!(t.app.dialog, Some(Dialog::ConfirmClose { tab }) if tab == id),
            "closing must ask"
        );
        t.app.ws_autosave(1e9, true);
        assert!(rec.is_file(), "pending recovery deleted while asking");
        // Exit without hot exit asks about it too.
        t.app.dialog = None;
        t.app.settings.workspace.hot_exit = false;
        t.app.exiting = true;
        t.app.handle_close_request(&t.ctx.clone());
        assert!(
            matches!(t.app.dialog, Some(Dialog::ConfirmClose { tab }) if tab == id),
            "exit must ask"
        );
        assert!(rec.is_file());
        assert!(
            t.app.tabs[i].ws.pending.is_some(),
            "the checks above ran on a pending recovery"
        );
    }

    /// A restore whose delta no longer matches the file never deletes the
    /// recovery file: it is set aside (`.rec.rechazado`), reported with its
    /// location, and survives every session cleanup.
    #[test]
    fn rejected_delta_restore_is_set_aside_and_reported() {
        let root = test_root("rej");
        let f = root.join("files").join("r.txt");
        fs::write(&f, "base original\n").unwrap();
        let mut t = start(root.clone());
        assert!(t.app.open_path_with(f.clone(), None));
        wait_loaded(&mut t);
        let i = t.app.active;
        t.app.tabs[i].doc.insert(0, "MIO ").unwrap();
        assert!(t.app.ws_exit_save().is_empty());
        let uid = t.app.tabs[i].ws.uid.clone();
        let keep = std::env::temp_dir().join(format!("rej-keep-{}", crate::insert::uuid_v4()));
        copy_dir(&sdir(&t), &keep);
        drop(t);
        // Changed while My Edit was closed: the delta cannot apply.
        let mut t = restart_with(&root, &keep, &[(&f, b"otra cosa\n")]);
        let _ = fs::remove_dir_all(&keep);
        wait_loaded(&mut t);
        let ctx = t.ctx.clone();
        t.app.ws_poll_tabs(&ctx, 0.0);
        let aside = sdir(&t).join(format!("{uid}.rec.rechazado"));
        assert!(aside.is_file(), "set aside");
        let msg = t.app.errors.iter().cloned().collect::<Vec<_>>().join("\n");
        assert!(msg.contains("SIN esos cambios"), "{msg}");
        assert!(msg.contains(&aside.display().to_string()), "{msg}");
        t.app.ws_autosave(1e9, true);
        assert!(t.app.ws_exit_save().is_empty());
        assert!(aside.is_file(), "cleanup must never delete it");
        let (_, delta) = read_recovery(&aside).unwrap();
        assert_eq!(delta.added, b"MIO ");
    }

    /// Item 3: a recovery job created before an in-place save started (an
    /// older write) can never replace the staged recovery the save hook
    /// wrote, nor can any older write replace a newer one.
    #[test]
    fn older_recovery_write_never_replaces_staged_recovery() {
        let root = test_root("order");
        let f = root.join("files").join("o.txt");
        fs::write(&f, "contenido\n").unwrap();
        let mut t = start(root.clone());
        assert!(t.app.open_path_with(f.clone(), None));
        wait_loaded(&mut t);
        let i = t.app.active;
        t.app.tabs[i].doc.insert(0, "uno ").unwrap();
        let dir = sdir(&t);
        // Queued for the background writer, not run yet (its snapshot is
        // turned into the bytes it would write: a live snapshot keeps the
        // file mapped, which Windows does not let an in-place save
        // overwrite).
        let old: Vec<_> = t
            .app
            .recovery_jobs(&dir)
            .into_iter()
            .map(|j| {
                let text = j.snapshot.bytes(0..j.snapshot.len()).into_owned();
                (j.gate, j.seq, j.file, j.header, EditDelta::from_text(&text))
            })
            .collect();
        assert_eq!(old.len(), 1);
        // The in-place save records its staged copy (save thread).
        t.app.set_staged_hook(i);
        let uid = t.app.tabs[i].ws.uid.clone();
        t.app.tabs[i]
            .doc
            .save_blocking_with(myedit_core::SaveOptions {
                method: myedit_core::SaveMethod::InPlace,
                ..Default::default()
            })
            .unwrap();
        let rec = dir.join(format!("{uid}.rec"));
        assert!(session::read_recovery_header(&rec)
            .unwrap()
            .staged
            .is_some());
        // The older write lands late: dropped.
        for (gate, seq, file, header, delta) in old {
            assert!(!session::write_recovery_ordered(&gate, seq, &file, &header, &delta).unwrap());
        }
        assert!(
            session::read_recovery_header(&rec)
                .unwrap()
                .staged
                .is_some(),
            "an older write replaced the staged recovery"
        );
        // No temporary file left behind.
        let tmps: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(tmps.is_empty());
    }

    /// Item 3: writes of one recovery file from several threads in any
    /// order: the file always ends with the highest write number.
    #[test]
    fn concurrent_recovery_writes_keep_the_newest() {
        let root = test_root("race");
        let dir = root.join("session");
        let file = dir.join("x.rec");
        let gate = RecGate::default();
        let handles: Vec<_> = (1..=16u64)
            .rev()
            .map(|seq| {
                let (gate, file) = (Arc::clone(&gate), file.clone());
                std::thread::spawn(move || {
                    let h = RecoveryHeader::default();
                    let d = EditDelta::from_text(format!("v{seq}").as_bytes());
                    session::write_recovery_ordered(&gate, seq, &file, &h, &d).unwrap()
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(*gate.lock().unwrap(), 16);
        let (_, d) = read_recovery(&file).unwrap();
        assert_eq!(d.added, b"v16");
        assert!(!session::write_recovery_ordered(
            &gate,
            3,
            &file,
            &RecoveryHeader::default(),
            &EditDelta::from_text(b"viejo")
        )
        .unwrap());
        assert_eq!(read_recovery(&file).unwrap().1.added, b"v16");
        let _ = fs::remove_dir_all(&root);
    }
}
