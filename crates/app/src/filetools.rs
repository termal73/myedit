//! File tools: open a byte/line range of a huge file, "Abrir avanzado"
//! (fixed-width view), split and combine files, checksums, verify after
//! save, statistics and the spell checker.
//!
//! Child module of `app` (it needs the tabs, dialogs and messages). The
//! engine lives in the `myedit-filetools` crate; this file has the forms,
//! the background jobs and the glue.

use std::collections::HashMap;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;

use eframe::egui::{self, Align2, Context, Id, Pos2, RichText, TextEdit, Ui};
#[cfg(feature = "e2e")]
use myedit_core::SaveOptions;
use myedit_core::{Document, OpenOptions, Snapshot};
use myedit_filetools::combine::{combine_files, CombineOptions, CombineReport, Separator};
use myedit_filetools::hash::{hash_file, hash_snapshot, verify_saved, Algo, Verification};
use myedit_filetools::range::{
    check_range, extract, fixed_width_copy, lines_to_bytes, recover_journal, stamp, write_back,
    FileStamp, Journal, WriteBack, WriteBackKind,
};
use myedit_filetools::spell::{self, Language, Speller};
use myedit_filetools::split::{
    part_name, split_file, SepPlace, SplitMode, SplitOptions, SplitReport, DEFAULT_PATTERN,
};
use myedit_filetools::stats::{stats_of, Stats};
use myedit_filetools::{parse_size, Progress, ToolError, ToolResult};

use super::{save_encodings, Dialog, MyEditApp, Tab};
use crate::commands::{Command, Menu};
use crate::editor::EditorOutput;
use crate::format;
use crate::settings;

use super::app_commands::AppRegistry;

pub(super) const LOCK_RANGE: &str =
    "Rango abierto en solo lectura (Archivo › Permitir editar el rango)";
pub(super) const LOCK_FIXED: &str = "Vista de ancho fijo: solo lectura";

#[cfg(feature = "e2e")]
#[path = "filetools_e2e.rs"]
mod e2e;
#[cfg(test)]
#[path = "filetools_tests.rs"]
mod tests;

/// Largest visible text checked at once.
const SPELL_WINDOW: u64 = 256 << 10;

// ----------------------------------------------------------------------
// State
// ----------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RangeKind {
    /// A byte or line range of `origin`, which can be written back.
    Range,
    /// Fixed-width view of `origin` (never written back).
    Fixed,
}

/// What a tab opened by "Abrir rango" / "Abrir avanzado" is a view of.
pub(super) struct RangeInfo {
    pub origin: PathBuf,
    /// Bytes of `origin` the tab holds.
    pub range: Range<u64>,
    /// State of `origin` when the range was read.
    pub stamp: FileStamp,
    pub read_only: bool,
    pub kind: RangeKind,
    /// The extracted copy the tab edits.
    pub temp: PathBuf,
    /// A write-back is running: do not start another.
    pub writing: bool,
    /// Saved into `temp` but not written back into `origin` yet (the last
    /// write-back failed): the tab counts as unsaved.
    pub unwritten: bool,
    /// Close the tab once the running write-back succeeds ("Guardar" in
    /// the close prompt).
    pub close_after_write: bool,
}

impl RangeInfo {
    /// What the session keeps of a range tab (`None` for the fixed-width
    /// view, which is never written back).
    pub(super) fn to_state(&self) -> Option<crate::session::RangeState> {
        (self.kind == RangeKind::Range).then(|| crate::session::RangeState {
            origin: self.origin.clone(),
            start: self.range.start,
            end: self.range.end,
            editable: !self.read_only,
            origin_len: self.stamp.len,
            origin_mtime_ns: self.stamp.modified.and_then(mtime_ns),
            unwritten: self.unwritten,
        })
    }

    fn from_state(s: &crate::session::RangeState, temp: PathBuf) -> RangeInfo {
        RangeInfo {
            origin: s.origin.clone(),
            range: s.start..s.end,
            stamp: FileStamp {
                len: s.origin_len,
                modified: s
                    .origin_mtime_ns
                    .map(|ns| std::time::UNIX_EPOCH + std::time::Duration::from_nanos(ns)),
            },
            read_only: !s.editable,
            kind: RangeKind::Range,
            temp,
            writing: false,
            unwritten: s.unwritten,
            close_after_write: false,
        }
    }
}

fn mtime_ns(t: std::time::SystemTime) -> Option<u64> {
    t.duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_nanos()).ok())
}

struct Job {
    title: String,
    progress: Arc<Progress>,
    rx: Receiver<Out>,
    /// Writes into a user's file (range write-back): never cancelled on
    /// exit, always waited for.
    write: bool,
    /// The file a write-back writes (one write-back per file at a time).
    target: Option<PathBuf>,
}

enum Out {
    Opened(ToolResult<Opened>),
    Split(ToolResult<SplitReport>),
    Combined(ToolResult<(CombineReport, PathBuf)>, bool),
    Hashes(String, ToolResult<Vec<(Algo, String)>>),
    Stats(ToolResult<(Stats, Option<Stats>)>),
    WroteBack(u64, PathBuf, ToolResult<WriteBack>),
    Verified(String, ToolResult<Verification>),
}

struct Opened {
    temp: PathBuf,
    info: RangeInfo,
    /// What became of a journal left by an interrupted write-back.
    note: Option<String>,
}

/// The warning for the user about a journal played back or discarded
/// (see [`recover_journal`]).
fn journal_note(path: &Path, j: Journal) -> Option<String> {
    match j {
        Journal::Restored => Some(format!(
            "Una escritura de rango anterior en «{}» quedó a medias (cierre inesperado) y se ha restaurado el contenido que tenía antes.",
            path.display()
        )),
        Journal::Discarded(w) => Some(w),
        Journal::None | Journal::Clean => None,
    }
}

/// Whether process `pid` still runs (when unsure: yes).
fn pid_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ACCESS_DENIED};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        const STILL_ACTIVE: u32 = 259;
        // SAFETY: handle opened and closed here.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return GetLastError() == ERROR_ACCESS_DENIED;
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(h, &mut code);
            CloseHandle(h);
            ok == 0 || code == STILL_ACTIVE
        }
    }
    #[cfg(target_os = "linux")]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = pid;
        true
    }
}

/// Removes the range temp folders (`myedit-ranges-<pid>[-<id>]`) in `dir`
/// left by runs that crashed or whose session was never restored: older
/// than `max_age`, of a process that no longer runs, and not in `keep`.
/// How many were removed.
pub(super) fn sweep_stale_range_dirs(
    dir: &Path,
    keep: &[PathBuf],
    max_age: std::time::Duration,
) -> usize {
    let mut removed = 0;
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(pid) = name
            .strip_prefix("myedit-ranges-")
            .and_then(|r| r.split('-').next())
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let old = e
            .metadata()
            .ok()
            .filter(|m| m.is_dir())
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age >= max_age);
        if old
            && pid != std::process::id()
            && !pid_alive(pid)
            && !keep.iter().any(|k| k.starts_with(&p))
            && fs::remove_dir_all(&p).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

fn spawn(title: impl Into<String>, f: impl FnOnce(&Progress) -> Out + Send + 'static) -> Job {
    let progress = Progress::new();
    let (tx, rx) = mpsc::channel();
    let p = progress.clone();
    std::thread::spawn(move || {
        let out = f(&p);
        let _ = tx.send(out);
    });
    Job {
        title: title.into(),
        progress,
        rx,
        write: false,
        target: None,
    }
}

#[derive(Default)]
pub(super) struct FileTools {
    panel: Option<Panel>,
    job: Option<Job>,
    verifies: Vec<Job>,
    /// Snapshot taken when a save started, to verify it afterwards.
    verify_snaps: HashMap<u64, Snapshot>,
    temp_seq: u32,
    temp_root: Option<PathBuf>,
    /// Macro to run on the tab "Abrir avanzado" is opening.
    open_macro: Option<PathBuf>,
    /// Temp folders of earlier runs whose range tabs the session reopened:
    /// cleaned at exit like `temp_root`.
    adopted_roots: Vec<PathBuf>,
    /// Temp files that cannot be deleted yet (a job reads them).
    deferred_delete: Vec<PathBuf>,
    /// Range tabs (ids) whose write-back waits for another one into the
    /// same file to finish.
    write_queue: Vec<u64>,
    /// The session is being restored: a leftover journal is reported
    /// instead of asked about (the tab and its hot-exit changes open).
    pub(super) restoring: bool,
    // Spell checking.
    langs: Vec<Language>,
    langs_loaded: bool,
    spellers: HashMap<String, SpellerSlot>,
    doc_lang: HashMap<u64, String>,
    visible: Option<(u64, Range<u64>)>,
    cache: Option<SpellCache>,
    pub(super) squiggles: Vec<Range<u64>>,
    squiggle_caret: Option<u64>,
    dict_rev: u64,
    popup: Option<SpellPopup>,
    #[cfg(feature = "e2e")]
    e2e: Option<e2e::E2e>,
    #[cfg(feature = "e2e")]
    e2e_ready: bool,
}

enum SpellerSlot {
    Loading(Receiver<Result<Speller, String>>),
    Ready(Box<Speller>),
    Failed(String),
}

struct SpellCache {
    tab: u64,
    version: u64,
    range: Range<u64>,
    lang: String,
    rev: u64,
    all: Vec<Range<u64>>,
}

struct SpellPopup {
    tab: u64,
    version: u64,
    range: Range<u64>,
    word: String,
    suggestions: Vec<String>,
    pos: Pos2,
    lang: String,
}

// ----------------------------------------------------------------------
// Forms
// ----------------------------------------------------------------------

enum Panel {
    OpenRange(OpenRangeForm),
    OpenAdvanced(AdvancedForm),
    Split(SplitForm),
    Combine(CombineForm),
    Checksum(ChecksumForm),
    Stats(StatsForm),
}

/// What the app knows that the forms need.
struct Env {
    active_path: Option<PathBuf>,
    open_paths: Vec<PathBuf>,
    has_selection: bool,
    busy: bool,
}

#[derive(Clone)]
struct OpenRangeForm {
    path: String,
    by_lines: bool,
    start: String,
    end: String,
    by_length: bool,
    first_line: String,
    line_count: String,
    read_only: bool,
}

impl OpenRangeForm {
    fn new(path: Option<PathBuf>) -> Self {
        OpenRangeForm {
            path: path
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            by_lines: false,
            start: "0".into(),
            end: "100 MB".into(),
            by_length: true,
            first_line: "1".into(),
            line_count: "1000000".into(),
            read_only: true,
        }
    }
}

#[derive(Clone)]
struct AdvancedForm {
    path: String,
    /// Bytes per line; empty: the file opens as usual.
    width: String,
    /// Macro run on the document once it is open (optional).
    macro_path: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SplitKind {
    Lines,
    Size,
    Parts,
    Separator,
}

#[derive(Clone)]
struct SplitForm {
    path: String,
    out_dir: String,
    pattern: String,
    kind: SplitKind,
    lines: String,
    size: String,
    parts: String,
    sep: String,
    sep_regex: bool,
    sep_case: bool,
    sep_place: SepPlace,
    respect_lines: bool,
    bom_every_part: bool,
    overwrite: bool,
}

impl SplitForm {
    fn new(path: Option<PathBuf>) -> Self {
        let out_dir = path
            .as_ref()
            .and_then(|p| p.parent())
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        SplitForm {
            path: path
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            out_dir,
            pattern: DEFAULT_PATTERN.into(),
            kind: SplitKind::Lines,
            lines: "100000".into(),
            size: "100 MB".into(),
            parts: "4".into(),
            sep: String::new(),
            sep_regex: false,
            sep_case: true,
            sep_place: SepPlace::StartsPart,
            respect_lines: true,
            bom_every_part: false,
            overwrite: false,
        }
    }
}

#[derive(Clone)]
struct CombineForm {
    files: Vec<PathBuf>,
    output: String,
    sep_kind: u8, // 0 none, 1 newline, 2 text
    sep_text: String,
    ensure_newline: bool,
    /// Index in `save_encodings()` + 1; 0 = as the first file.
    encoding: usize,
    bom: u8, // 0 as the first file, 1 yes, 2 no
    overwrite: bool,
    open_result: bool,
}

impl CombineForm {
    fn new() -> Self {
        CombineForm {
            files: Vec::new(),
            output: String::new(),
            sep_kind: 0,
            sep_text: "\\n".into(),
            ensure_newline: true,
            encoding: 0,
            bom: 0,
            overwrite: false,
            open_result: true,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HashSource {
    File,
    Document,
    Selection,
}

struct ChecksumForm {
    source: HashSource,
    path: String,
    algos: [bool; 4],
    results: Vec<(Algo, String)>,
    label: String,
    compare: String,
}

struct StatsForm {
    doc: Option<Stats>,
    selection: Option<Stats>,
    error: Option<String>,
}

enum Act {
    Close,
    StartRange(OpenRangeForm),
    StartAdvanced(AdvancedForm),
    StartSplit(SplitForm),
    StartCombine(CombineForm),
    StartChecksum(HashSource, String, Vec<Algo>),
    RecalcStats,
}

fn pick_file(title: &str, current: &str) -> Option<PathBuf> {
    let mut d = rfd::FileDialog::new().set_title(title);
    if let Some(dir) = Path::new(current).parent().filter(|p| p.is_dir()) {
        d = d.set_directory(dir);
    }
    d.pick_file()
}

fn path_row(ui: &mut Ui, text: &mut String, title: &str) {
    ui.horizontal(|ui| {
        let w = (ui.available_width() - 90.0).max(120.0);
        ui.add(TextEdit::singleline(text).desired_width(w));
        if ui.button("Examinar…").clicked() {
            if let Some(p) = pick_file(title, text) {
                *text = p.to_string_lossy().into_owned();
            }
        }
    });
}

fn file_size_hint(ui: &mut Ui, path: &str) {
    if let Ok(m) = fs::metadata(path.trim()) {
        if m.is_file() {
            ui.label(
                RichText::new(format!(
                    "Tamaño: {} ({} bytes)",
                    format::size(m.len()),
                    format::num(m.len())
                ))
                .weak(),
            );
        }
    }
}

impl Panel {
    fn title(&self) -> &'static str {
        match self {
            Panel::OpenRange(_) => "Abrir rango de archivo",
            Panel::OpenAdvanced(_) => "Abrir avanzado: líneas de ancho fijo",
            Panel::Split(_) => "Dividir archivo",
            Panel::Combine(_) => "Combinar archivos",
            Panel::Checksum(_) => "Sumas de comprobación",
            Panel::Stats(_) => "Contar palabras y caracteres",
        }
    }

    fn show(&mut self, ui: &mut Ui, env: &Env) -> Option<Act> {
        match self {
            Panel::OpenRange(f) => open_range_form(ui, f, env),
            Panel::OpenAdvanced(f) => advanced_form(ui, f, env),
            Panel::Split(f) => split_form(ui, f, env),
            Panel::Combine(f) => combine_form(ui, f, env),
            Panel::Checksum(f) => checksum_form(ui, f, env),
            Panel::Stats(f) => stats_form(ui, f, env),
        }
    }
}

fn buttons(ui: &mut Ui, ok: &str, enabled: bool) -> Option<bool> {
    // Some(true) = accept, Some(false) = cancel.
    let mut r = None;
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        if ui.add_enabled(enabled, egui::Button::new(ok)).clicked() {
            r = Some(true);
        }
        if ui.button("Cerrar").clicked() {
            r = Some(false);
        }
    });
    r
}

fn open_range_form(ui: &mut Ui, f: &mut OpenRangeForm, env: &Env) -> Option<Act> {
    ui.label("Abre solo una parte de un archivo enorme, sin cargarlo entero.");
    egui::Grid::new("ft-range")
        .num_columns(2)
        .spacing([8.0, 6.0])
        .show(ui, |ui| {
            ui.label("Archivo:");
            path_row(ui, &mut f.path, "Archivo del que abrir un rango");
            ui.end_row();
            ui.label("");
            file_size_hint(ui, &f.path);
            ui.end_row();
            ui.label("Rango por:");
            ui.horizontal(|ui| {
                ui.radio_value(&mut f.by_lines, false, "Bytes");
                ui.radio_value(&mut f.by_lines, true, "Líneas");
            });
            ui.end_row();
            if f.by_lines {
                ui.label("Primera línea:");
                ui.add(TextEdit::singleline(&mut f.first_line).desired_width(160.0));
                ui.end_row();
                ui.label("Número de líneas:");
                ui.horizontal(|ui| {
                    ui.add(
                        TextEdit::singleline(&mut f.line_count)
                            .desired_width(160.0)
                            .hint_text("vacío = hasta el final"),
                    );
                });
                ui.end_row();
            } else {
                ui.label("Inicio (bytes):");
                ui.add(
                    TextEdit::singleline(&mut f.start)
                        .desired_width(160.0)
                        .hint_text("p. ej. 2 GB"),
                );
                ui.end_row();
                ui.label("");
                ui.horizontal(|ui| {
                    ui.radio_value(&mut f.by_length, true, "Longitud");
                    ui.radio_value(&mut f.by_length, false, "Final");
                });
                ui.end_row();
                ui.label(if f.by_length {
                    "Longitud:"
                } else {
                    "Final (bytes):"
                });
                ui.add(
                    TextEdit::singleline(&mut f.end)
                        .desired_width(160.0)
                        .hint_text("vacío = hasta el final"),
                );
                ui.end_row();
            }
        });
    ui.checkbox(&mut f.read_only, "Abrir en solo lectura");
    ui.label(
        RichText::new(
            "Con la edición activada, Guardar escribe el rango de vuelta en el archivo original.",
        )
        .small()
        .weak(),
    );
    let ok = !f.path.trim().is_empty() && !env.busy;
    match buttons(ui, "Abrir rango", ok) {
        Some(true) => Some(Act::StartRange(f.clone())),
        Some(false) => Some(Act::Close),
        None => None,
    }
}

fn advanced_form(ui: &mut Ui, f: &mut AdvancedForm, env: &Env) -> Option<Act> {
    ui.label("Abre un archivo cortado en líneas de N bytes (vista de solo lectura) y, si se indica, ejecuta una macro en ese documento.");
    egui::Grid::new("ft-adv")
        .num_columns(2)
        .spacing([8.0, 6.0])
        .show(ui, |ui| {
            ui.label("Archivo:");
            path_row(ui, &mut f.path, "Archivo que abrir");
            ui.end_row();
            ui.label("Bytes por línea:");
            ui.horizontal(|ui| {
                ui.add(TextEdit::singleline(&mut f.width).desired_width(120.0));
                ui.label(
                    RichText::new("vacío: abrir el archivo tal cual")
                        .small()
                        .weak(),
                );
            });
            ui.end_row();
            ui.label("Macro del documento:");
            ui.horizontal(|ui| {
                let w = (ui.available_width() - 90.0).max(120.0);
                ui.add(
                    TextEdit::singleline(&mut f.macro_path)
                        .hint_text("(ninguna)")
                        .desired_width(w),
                );
                if ui.button("Examinar…").clicked() {
                    if let Some(p) = rfd::FileDialog::new()
                        .set_title("Macro que ejecutar al abrir")
                        .add_filter("Macros (*.jsee, *.js)", &["jsee", "js"])
                        .pick_file()
                    {
                        f.macro_path = p.to_string_lossy().into_owned();
                    }
                }
            });
            ui.end_row();
        });
    ui.label(RichText::new("Se crea una copia temporal con los saltos añadidos; el archivo original no se modifica.").small().weak());
    let ok = !f.path.trim().is_empty() && !env.busy;
    match buttons(ui, "Abrir", ok) {
        Some(true) => Some(Act::StartAdvanced(f.clone())),
        Some(false) => Some(Act::Close),
        None => None,
    }
}

fn split_form(ui: &mut Ui, f: &mut SplitForm, env: &Env) -> Option<Act> {
    egui::Grid::new("ft-split")
        .num_columns(2)
        .spacing([8.0, 6.0])
        .show(ui, |ui| {
            ui.label("Archivo:");
            path_row(ui, &mut f.path, "Archivo que dividir");
            ui.end_row();
            ui.label("Carpeta de salida:");
            ui.horizontal(|ui| {
                let w = (ui.available_width() - 90.0).max(120.0);
                ui.add(TextEdit::singleline(&mut f.out_dir).desired_width(w));
                if ui.button("Examinar…").clicked() {
                    if let Some(p) = rfd::FileDialog::new()
                        .set_title("Carpeta de salida")
                        .pick_folder()
                    {
                        f.out_dir = p.to_string_lossy().into_owned();
                    }
                }
            });
            ui.end_row();
            ui.label("Nombre de las partes:");
            ui.add(TextEdit::singleline(&mut f.pattern).desired_width(260.0));
            ui.end_row();
            ui.label("");
            let sample = part_name(&f.pattern, Path::new(f.path.trim()), 1, 3);
            ui.label(
                RichText::new(format!("{{nombre}} {{n}} {{ext}}  →  {sample}"))
                    .small()
                    .weak(),
            );
            ui.end_row();
            ui.label("Dividir:");
            ui.vertical(|ui| {
                ui.radio_value(&mut f.kind, SplitKind::Lines, "Por número de líneas");
                ui.radio_value(&mut f.kind, SplitKind::Size, "Por tamaño");
                ui.radio_value(&mut f.kind, SplitKind::Parts, "En un número de partes");
                ui.radio_value(
                    &mut f.kind,
                    SplitKind::Separator,
                    "Por una línea separadora",
                );
            });
            ui.end_row();
            match f.kind {
                SplitKind::Lines => {
                    ui.label("Líneas por parte:");
                    ui.add(TextEdit::singleline(&mut f.lines).desired_width(160.0));
                    ui.end_row();
                }
                SplitKind::Size => {
                    ui.label("Tamaño máximo por parte:");
                    ui.add(
                        TextEdit::singleline(&mut f.size)
                            .desired_width(160.0)
                            .hint_text("p. ej. 100 MB"),
                    );
                    ui.end_row();
                }
                SplitKind::Parts => {
                    ui.label("Número de partes:");
                    ui.add(TextEdit::singleline(&mut f.parts).desired_width(160.0));
                    ui.end_row();
                }
                SplitKind::Separator => {
                    ui.label("Línea que contiene:");
                    ui.add(TextEdit::singleline(&mut f.sep).desired_width(260.0));
                    ui.end_row();
                    ui.label("");
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut f.sep_regex, "Expresión regular");
                        ui.checkbox(&mut f.sep_case, "Distinguir mayúsculas");
                    });
                    ui.end_row();
                    ui.label("Esa línea:");
                    ui.vertical(|ui| {
                        ui.radio_value(
                            &mut f.sep_place,
                            SepPlace::StartsPart,
                            "Empieza la parte nueva",
                        );
                        ui.radio_value(
                            &mut f.sep_place,
                            SepPlace::EndsPart,
                            "Termina la parte anterior",
                        );
                        ui.radio_value(&mut f.sep_place, SepPlace::Discard, "Se descarta");
                    });
                    ui.end_row();
                }
            }
        });
    if matches!(f.kind, SplitKind::Size | SplitKind::Parts) {
        ui.checkbox(&mut f.respect_lines, "Cortar solo entre líneas");
    }
    ui.checkbox(
        &mut f.bom_every_part,
        "Repetir la marca BOM en todas las partes (si el original la tiene)",
    );
    ui.checkbox(&mut f.overwrite, "Sobrescribir partes existentes");
    ui.label(RichText::new("La codificación se conserva. Si algo falla o se cancela, se borran las partes ya escritas.").small().weak());
    let ok = !f.path.trim().is_empty() && !f.out_dir.trim().is_empty() && !env.busy;
    match buttons(ui, "Dividir", ok) {
        Some(true) => Some(Act::StartSplit(f.clone())),
        Some(false) => Some(Act::Close),
        None => None,
    }
}

fn combine_form(ui: &mut Ui, f: &mut CombineForm, env: &Env) -> Option<Act> {
    ui.label("Archivos, en el orden en que se unirán:");
    let mut remove = None;
    let mut swap = None;
    egui::ScrollArea::vertical()
        .max_height(170.0)
        .id_salt("ft-comb-list")
        .show(ui, |ui| {
            let n = f.files.len();
            for (i, p) in f.files.iter().enumerate() {
                ui.horizontal(|ui| {
                    ui.label(format!("{}.", i + 1));
                    if ui
                        .add_enabled(i > 0, egui::Button::new("▲").small())
                        .clicked()
                    {
                        swap = Some((i - 1, i));
                    }
                    if ui
                        .add_enabled(i + 1 < n, egui::Button::new("▼").small())
                        .clicked()
                    {
                        swap = Some((i, i + 1));
                    }
                    if ui.small_button("Quitar").clicked() {
                        remove = Some(i);
                    }
                    ui.add(egui::Label::new(p.to_string_lossy()).truncate());
                });
            }
            if f.files.is_empty() {
                ui.label(RichText::new("(ninguno)").weak());
            }
        });
    if let Some((a, b)) = swap {
        f.files.swap(a, b);
    }
    if let Some(i) = remove {
        f.files.remove(i);
    }
    ui.horizontal(|ui| {
        if ui.button("Añadir archivos…").clicked() {
            if let Some(v) = rfd::FileDialog::new()
                .set_title("Archivos que combinar")
                .pick_files()
            {
                f.files.extend(v);
            }
        }
        if ui.button("Añadir pestañas abiertas").clicked() {
            for p in &env.open_paths {
                if !f.files.contains(p) {
                    f.files.push(p.clone());
                }
            }
        }
        if ui.button("Ordenar por nombre").clicked() {
            f.files
                .sort_by_key(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()));
        }
        if ui.button("Vaciar").clicked() {
            f.files.clear();
        }
    });
    ui.separator();
    egui::Grid::new("ft-comb")
        .num_columns(2)
        .spacing([8.0, 6.0])
        .show(ui, |ui| {
            ui.label("Archivo de salida:");
            ui.horizontal(|ui| {
                let w = (ui.available_width() - 90.0).max(120.0);
                ui.add(TextEdit::singleline(&mut f.output).desired_width(w));
                if ui.button("Examinar…").clicked() {
                    if let Some(p) = rfd::FileDialog::new()
                        .set_title("Guardar el archivo combinado")
                        .save_file()
                    {
                        f.output = p.to_string_lossy().into_owned();
                    }
                }
            });
            ui.end_row();
            ui.label("Entre archivos:");
            ui.horizontal(|ui| {
                ui.radio_value(&mut f.sep_kind, 0, "Nada");
                ui.radio_value(&mut f.sep_kind, 1, "Salto de línea");
                ui.radio_value(&mut f.sep_kind, 2, "Texto");
                if f.sep_kind == 2 {
                    ui.add(
                        TextEdit::singleline(&mut f.sep_text)
                            .desired_width(120.0)
                            .hint_text("\\n \\t"),
                    );
                }
            });
            ui.end_row();
            let encs = save_encodings();
            ui.label("Codificación:");
            let cur = if f.encoding == 0 {
                "La del primer archivo".to_string()
            } else {
                encs.get(f.encoding - 1)
                    .map_or(String::new(), |e| e.name().to_string())
            };
            egui::ComboBox::from_id_salt("ft-comb-enc")
                .selected_text(cur)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut f.encoding, 0, "La del primer archivo");
                    for (i, e) in encs.iter().enumerate() {
                        ui.selectable_value(&mut f.encoding, i + 1, e.name());
                    }
                });
            ui.end_row();
            ui.label("Marca BOM:");
            ui.horizontal(|ui| {
                ui.radio_value(&mut f.bom, 0, "Como el primero");
                ui.radio_value(&mut f.bom, 1, "Con BOM");
                ui.radio_value(&mut f.bom, 2, "Sin BOM");
            });
            ui.end_row();
        });
    ui.checkbox(
        &mut f.ensure_newline,
        "Añadir un salto solo si el archivo anterior no termina en uno",
    );
    ui.checkbox(
        &mut f.overwrite,
        "Sobrescribir si el archivo de salida existe",
    );
    ui.checkbox(&mut f.open_result, "Abrir el resultado al terminar");
    let ok = f.files.len() >= 2 && !f.output.trim().is_empty() && !env.busy;
    match buttons(ui, "Combinar", ok) {
        Some(true) => Some(Act::StartCombine(f.clone())),
        Some(false) => Some(Act::Close),
        None => None,
    }
}

fn checksum_form(ui: &mut Ui, f: &mut ChecksumForm, env: &Env) -> Option<Act> {
    ui.horizontal(|ui| {
        ui.radio_value(&mut f.source, HashSource::File, "Archivo");
        ui.radio_value(&mut f.source, HashSource::Document, "Documento activo");
        ui.add_enabled_ui(env.has_selection, |ui| {
            ui.radio_value(&mut f.source, HashSource::Selection, "Selección");
        });
    });
    match f.source {
        HashSource::File => path_row(ui, &mut f.path, "Archivo del que calcular la suma"),
        HashSource::Document => {
            ui.label(RichText::new("Contenido del documento en UTF-8 (puede diferir del archivo si usa otra codificación o BOM).").small().weak());
        }
        HashSource::Selection => {
            ui.label(
                RichText::new("Bytes UTF-8 del texto seleccionado.")
                    .small()
                    .weak(),
            );
        }
    }
    ui.horizontal(|ui| {
        for (i, a) in Algo::ALL.iter().enumerate() {
            ui.checkbox(&mut f.algos[i], a.name());
        }
    });
    let mut act = None;
    ui.horizontal(|ui| {
        let ok = !env.busy
            && f.algos.iter().any(|b| *b)
            && (f.source != HashSource::File || !f.path.trim().is_empty());
        if ui.add_enabled(ok, egui::Button::new("Calcular")).clicked() {
            let algos: Vec<Algo> = Algo::ALL
                .iter()
                .zip(f.algos)
                .filter(|(_, on)| *on)
                .map(|(a, _)| *a)
                .collect();
            act = Some(Act::StartChecksum(f.source, f.path.clone(), algos));
        }
        if ui.button("Cerrar").clicked() {
            act = Some(Act::Close);
        }
    });
    if env.busy && f.results.is_empty() {
        ui.label("Calculando…");
    }
    if !f.results.is_empty() {
        ui.separator();
        ui.label(RichText::new(&f.label).weak());
        egui::Grid::new("ft-hash-res")
            .num_columns(3)
            .spacing([8.0, 4.0])
            .show(ui, |ui| {
                for (a, h) in &f.results {
                    ui.label(a.name());
                    ui.add(egui::Label::new(RichText::new(h).monospace()).selectable(true));
                    if ui.small_button("Copiar").clicked() {
                        ui.ctx().copy_text(h.clone());
                    }
                    ui.end_row();
                }
            });
        ui.horizontal(|ui| {
            ui.label("Comparar con:");
            ui.add(
                TextEdit::singleline(&mut f.compare)
                    .desired_width(320.0)
                    .hint_text("Pega aquí una suma"),
            );
        });
        let want = f.compare.trim().to_lowercase();
        if !want.is_empty() {
            match f.results.iter().find(|(_, h)| *h == want) {
                Some((a, _)) => {
                    ui.colored_label(
                        egui::Color32::from_rgb(40, 160, 70),
                        format!("Coincide ({})", a.name()),
                    );
                }
                None => {
                    ui.colored_label(ui.visuals().error_fg_color, "No coincide con ninguna");
                }
            }
        }
    }
    act
}

fn stats_form(ui: &mut Ui, f: &mut StatsForm, env: &Env) -> Option<Act> {
    let mut act = None;
    if let Some(e) = &f.error {
        ui.colored_label(ui.visuals().error_fg_color, e);
    }
    if env.busy && f.doc.is_none() {
        ui.label("Calculando…");
    }
    egui::Grid::new("ft-stats")
        .num_columns(3)
        .spacing([16.0, 4.0])
        .striped(true)
        .show(ui, |ui| {
            ui.label("");
            ui.label(RichText::new("Documento").strong());
            ui.label(RichText::new("Selección").strong());
            ui.end_row();
            type Getter = fn(&Stats) -> u64;
            let rows: [(&str, Getter); 6] = [
                ("Caracteres", |s| s.chars),
                ("Caracteres sin espacios", |s| s.chars_no_space),
                ("Palabras", |s| s.words),
                ("Líneas", |s| s.lines),
                ("Líneas con texto", |s| s.non_blank_lines),
                ("Bytes (UTF-8)", |s| s.bytes),
            ];
            for (name, get) in rows {
                ui.label(name);
                ui.label(f.doc.as_ref().map_or("…".into(), |s| format::num(get(s))));
                ui.label(
                    f.selection
                        .as_ref()
                        .map_or("—".into(), |s| format::num(get(s))),
                );
                ui.end_row();
            }
        });
    ui.horizontal(|ui| {
        if ui
            .add_enabled(!env.busy, egui::Button::new("Recalcular"))
            .clicked()
        {
            act = Some(Act::RecalcStats);
        }
        if ui.button("Cerrar").clicked() {
            act = Some(Act::Close);
        }
    });
    act
}

// ----------------------------------------------------------------------
// Spell checking helpers
// ----------------------------------------------------------------------

fn dict_dir() -> Option<PathBuf> {
    settings::config_dir().map(|d| d.join("dictionaries"))
}

impl FileTools {
    fn refresh_languages(&mut self) {
        self.langs = spell::languages(dict_dir().as_deref());
        self.langs_loaded = true;
    }

    /// The speller for `code`, starting its background load if needed.
    fn speller(&mut self, code: &str) -> Option<&Speller> {
        if !self.spellers.contains_key(code) {
            let (tx, rx) = mpsc::channel();
            let c = code.to_string();
            std::thread::spawn(move || {
                let dir = dict_dir();
                let words = dir.as_ref().map(|d| d.join(format!("{c}.user.txt")));
                let _ = tx.send(Speller::load(&c, dir.as_deref(), words));
            });
            self.spellers
                .insert(code.to_string(), SpellerSlot::Loading(rx));
        }
        let slot = self.spellers.get_mut(code)?;
        if let SpellerSlot::Loading(rx) = slot {
            match rx.try_recv() {
                Ok(Ok(s)) => *slot = SpellerSlot::Ready(Box::new(s)),
                Ok(Err(e)) => *slot = SpellerSlot::Failed(e),
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => {
                    *slot = SpellerSlot::Failed("No se pudo cargar el diccionario".into())
                }
            }
        }
        match self.spellers.get(code) {
            Some(SpellerSlot::Ready(s)) => Some(s),
            _ => None,
        }
    }

    fn speller_mut(&mut self, code: &str) -> Option<&mut Speller> {
        match self.spellers.get_mut(code) {
            Some(SpellerSlot::Ready(s)) => Some(s),
            _ => None,
        }
    }

    fn failed(&self, code: &str) -> Option<&str> {
        match self.spellers.get(code) {
            Some(SpellerSlot::Failed(e)) => Some(e),
            _ => None,
        }
    }
}

// ----------------------------------------------------------------------
// App glue
// ----------------------------------------------------------------------

impl MyEditApp {
    fn ft_env(&self) -> Env {
        let t = &self.tabs[self.active];
        let active_path = t
            .range
            .as_ref()
            .map(|r| r.origin.clone())
            .or_else(|| t.doc.path().map(Path::to_path_buf));
        Env {
            active_path,
            open_paths: self
                .tabs
                .iter()
                .filter(|t| t.range.is_none())
                .filter_map(|t| t.doc.path().map(Path::to_path_buf))
                .collect(),
            has_selection: !t.ed.selection().is_empty(),
            busy: self.ft.job.is_some() || self.ft.verifies.iter().any(|j| j.write),
        }
    }

    fn ft_default_lang(&self) -> String {
        if self.settings.spell_lang.is_empty() {
            "es_ES".into()
        } else {
            self.settings.spell_lang.clone()
        }
    }

    fn ft_lang_of(&self, tab: u64) -> String {
        self.ft
            .doc_lang
            .get(&tab)
            .cloned()
            .unwrap_or_else(|| self.ft_default_lang())
    }

    pub(super) fn ft_open_panel(&mut self, which: &str) {
        let env = self.ft_env();
        let p = env.active_path.clone();
        let panel = match which {
            "range" => Panel::OpenRange(OpenRangeForm::new(p)),
            "advanced" => Panel::OpenAdvanced(AdvancedForm {
                path: p
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                width: "100".into(),
                macro_path: String::new(),
            }),
            "split" => Panel::Split(SplitForm::new(p)),
            "combine" => {
                let mut f = CombineForm::new();
                if let Some(dir) = env.active_path.as_ref().and_then(|p| p.parent()) {
                    f.output = dir.join("combinado.txt").to_string_lossy().into_owned();
                }
                Panel::Combine(f)
            }
            "checksum" => Panel::Checksum(ChecksumForm {
                source: if p.is_some() {
                    HashSource::File
                } else {
                    HashSource::Document
                },
                path: p
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                algos: [true, true, true, true],
                results: Vec::new(),
                label: String::new(),
                compare: String::new(),
            }),
            _ => {
                self.ft.panel = Some(Panel::Stats(StatsForm {
                    doc: None,
                    selection: None,
                    error: None,
                }));
                self.ft_start_stats();
                return;
            }
        };
        self.ft.panel = Some(panel);
    }

    /// Draws the open tool window, the running job and the spelling popup.
    pub(super) fn ft_windows(&mut self, ctx: &Context) {
        if !self.ft.langs_loaded {
            self.ft.refresh_languages();
        }
        if let Some(mut panel) = self.ft.panel.take() {
            let env = self.ft_env();
            let mut open = true;
            let mut act = None;
            egui::Window::new(panel.title())
                .id(Id::unique("ft-panel-window"))
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_width(540.0)
                .show(ctx, |ui| act = panel.show(ui, &env));
            let mut keep = open;
            match act {
                Some(Act::Close) => keep = false,
                Some(a) => {
                    // Forms that run a job close; checksum/stats stay.
                    let stay = matches!(a, Act::StartChecksum(..) | Act::RecalcStats);
                    if !stay {
                        keep = false;
                    }
                    if keep {
                        self.ft.panel = Some(panel);
                    }
                    self.ft_act(ctx, a);
                    if !keep {
                        // nothing more
                    }
                    self.ft_job_window(ctx);
                    self.ft_popup(ctx);
                    return;
                }
                None => {}
            }
            if keep {
                self.ft.panel = Some(panel);
            }
        }
        self.ft_job_window(ctx);
        self.ft_popup(ctx);
    }

    fn ft_job_window(&mut self, ctx: &Context) {
        let Some(job) = &self.ft.job else { return };
        let mut cancel = false;
        egui::Window::new(crate::i18n::tr("Trabajando…"))
            .id(Id::unique("ft-job-window"))
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::RIGHT_BOTTOM, [-12.0, -40.0])
            .show(ctx, |ui| {
                ui.label(&job.title);
                let f = job.progress.fraction();
                ui.add(
                    egui::ProgressBar::new(f)
                        .desired_width(280.0)
                        .show_percentage(),
                );
                if ui.button("Cancelar").clicked() {
                    cancel = true;
                }
            });
        if cancel {
            job.progress.cancel();
        }
    }

    fn ft_act(&mut self, ctx: &Context, act: Act) {
        match act {
            Act::Close => {}
            Act::StartRange(f) => self.ft_start_range(&f),
            Act::StartAdvanced(f) => self.ft_start_advanced(&f),
            Act::StartSplit(f) => self.ft_start_split(&f),
            Act::StartCombine(f) => self.ft_start_combine(&f),
            Act::StartChecksum(src, path, algos) => self.ft_start_checksum(src, &path, algos),
            Act::RecalcStats => self.ft_start_stats(),
        }
        ctx.request_repaint();
    }

    fn ft_error(&mut self, e: impl std::fmt::Display) {
        self.errors.push_back(e.to_string());
    }

    fn ft_new_temp_dir(&mut self) -> PathBuf {
        let root = self
            .ft
            .temp_root
            .get_or_insert_with(|| {
                // One folder per window (several can run in one process).
                std::env::temp_dir().join(format!(
                    "myedit-ranges-{}-{}",
                    std::process::id(),
                    &crate::insert::uuid_v4()[..8]
                ))
            })
            .clone();
        self.ft.temp_seq += 1;
        root.join(self.ft.temp_seq.to_string())
    }

    // ---- open range / advanced -----------------------------------------

    fn ft_start_range(&mut self, f: &OpenRangeForm) {
        let path = PathBuf::from(f.path.trim());
        if self.ft_refuse_busy(&path) {
            return;
        }
        let len = match fs::metadata(&path) {
            Ok(m) if m.is_file() => m.len(),
            _ => return self.ft_error(format!("«{}» no es un archivo", path.display())),
        };
        let dir = self.ft_new_temp_dir();
        let read_only = f.read_only;
        enum Spec {
            Bytes(u64, u64),
            Lines(u64, Option<u64>),
        }
        let spec = if f.by_lines {
            let Some(first) = f
                .first_line
                .trim()
                .replace(['.', ','], "")
                .parse::<u64>()
                .ok()
                .filter(|n| *n >= 1)
            else {
                return self.ft_error("La primera línea debe ser un número desde 1");
            };
            let count = if f.line_count.trim().is_empty() {
                None
            } else {
                match f
                    .line_count
                    .trim()
                    .replace(['.', ',', '_'], "")
                    .parse::<u64>()
                {
                    Ok(n) if n >= 1 => Some(n),
                    _ => return self.ft_error("El número de líneas no es válido"),
                }
            };
            Spec::Lines(first - 1, count)
        } else {
            let Some(start) = parse_size(&f.start) else {
                return self.ft_error("El inicio no es válido (ejemplos: 0, 4096, 2 GB)");
            };
            let end = if f.end.trim().is_empty() {
                len
            } else {
                let Some(v) = parse_size(&f.end) else {
                    return self.ft_error(
                        "La longitud o el final no son válidos (ejemplos: 4096, 100 MB)",
                    );
                };
                if f.by_length {
                    start.saturating_add(v)
                } else {
                    v
                }
            };
            Spec::Bytes(start, end)
        };
        let title = format!(
            "Abriendo rango de «{}»",
            path.file_name()
                .map_or(String::new(), |n| n.to_string_lossy().into_owned())
        );
        self.ft.job = Some(spawn(title, move |p| {
            Out::Opened((|| -> ToolResult<Opened> {
                // A write-back interrupted by a crash is undone first
                // (only if the region is still as that write left it).
                let note = journal_note(&path, recover_journal(&path)?);
                let st = stamp(&path)?;
                let (range, label) = match spec {
                    Spec::Bytes(s, e) => {
                        let r = check_range(s, e, len)?;
                        let l = format!("bytes {}-{}", r.start, r.end);
                        (r, l)
                    }
                    Spec::Lines(first, count) => {
                        let r = lines_to_bytes(&path, first, count, p)?;
                        let n = count.map_or("fin".to_string(), |c| (first + c).to_string());
                        (r, format!("líneas {}-{}", first + 1, n))
                    }
                };
                fs::create_dir_all(&dir)?;
                let stem = path
                    .file_stem()
                    .map_or("archivo".into(), |s| s.to_string_lossy().into_owned());
                let ext = path
                    .extension()
                    .map_or(String::new(), |e| format!(".{}", e.to_string_lossy()));
                let temp = dir.join(format!("{stem} [{label}]{ext}"));
                extract(&path, range.clone(), &temp, p)?;
                Ok(Opened {
                    temp: temp.clone(),
                    info: RangeInfo {
                        origin: path,
                        range,
                        stamp: st,
                        read_only,
                        kind: RangeKind::Range,
                        temp,
                        writing: false,
                        unwritten: false,
                        close_after_write: false,
                    },
                    note,
                })
            })())
        }));
    }

    fn ft_start_advanced(&mut self, f: &AdvancedForm) {
        let path = PathBuf::from(f.path.trim());
        if self.ft_refuse_busy(&path) {
            return;
        }
        let len = match fs::metadata(&path) {
            Ok(m) if m.is_file() => m.len(),
            _ => return self.ft_error(format!("«{}» no es un archivo", path.display())),
        };
        let macro_path = match f.macro_path.trim() {
            "" => None,
            m => {
                let p = PathBuf::from(m);
                if !p.is_file() {
                    return self.ft_error(format!("No existe la macro «{}»", p.display()));
                }
                Some(p)
            }
        };
        if f.width.trim().is_empty() {
            // Opened as usual; the macro runs on that tab once it is the
            // active one.
            self.open_path(path);
            if let Some(m) = macro_path {
                let id = self.tabs[self.active].id;
                self.queue_document_macro(m, id);
            }
            return;
        }
        let Some(width) = f
            .width
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|w| (4..=1 << 20).contains(w))
        else {
            return self.ft_error("Los bytes por línea deben estar entre 4 y 1 048 576");
        };
        self.ft.open_macro = macro_path;
        let dir = self.ft_new_temp_dir();
        self.ft.job = Some(spawn("Preparando la vista de ancho fijo", move |p| {
            Out::Opened((|| -> ToolResult<Opened> {
                let note = journal_note(&path, recover_journal(&path)?);
                let st = stamp(&path)?;
                fs::create_dir_all(&dir)?;
                let stem = path
                    .file_stem()
                    .map_or("archivo".into(), |s| s.to_string_lossy().into_owned());
                let ext = path
                    .extension()
                    .map_or(String::new(), |e| format!(".{}", e.to_string_lossy()));
                let temp = dir.join(format!("{stem} [ancho {width}]{ext}"));
                fixed_width_copy(&path, &temp, width, p)?;
                Ok(Opened {
                    temp: temp.clone(),
                    info: RangeInfo {
                        origin: path,
                        range: 0..len,
                        stamp: st,
                        read_only: true,
                        kind: RangeKind::Fixed,
                        temp,
                        writing: false,
                        unwritten: false,
                        close_after_write: false,
                    },
                    note,
                })
            })())
        }));
    }

    fn ft_finish_open(&mut self, o: Opened) {
        if let Some(n) = o.note.clone() {
            self.ft_warn(n);
        }
        let opts = OpenOptions {
            read_mode: self.settings.large_file_reads.read_mode(),
            ..Default::default()
        };
        match Document::open_with(&o.temp, &opts) {
            Ok(doc) => {
                let tab = Tab {
                    view: super::views::TabView::in_group(self.new_tab_group()),
                    range: Some(o.info),
                    ..Tab::new(self.next_id, doc, 0)
                };
                self.next_id += 1;
                if self.tabs.get(self.active).is_some_and(|t| t.is_pristine()) {
                    self.tabs[self.active] = tab;
                } else {
                    self.tabs.push(tab);
                    self.active = self.tabs.len() - 1;
                }
                self.focus_editor = true;
                if let Some(m) = self.ft.open_macro.take() {
                    let id = self.tabs[self.active].id;
                    self.queue_document_macro(m, id);
                }
            }
            Err(e) => {
                self.ft.open_macro = None;
                self.ft_error(format!("No se pudo abrir el rango: {e}"))
            }
        }
    }

    /// A warning in a dialog (or in the error list when a dialog is open).
    fn ft_warn(&mut self, text: String) {
        if self.dialog.is_none() {
            self.dialog = Some(Dialog::Notice(text));
        } else {
            self.errors.push_back(text);
        }
    }

    /// Opening `path` normally while it has the journal of an interrupted
    /// range write-back: asks first (the file may hold half-written
    /// bytes). True when the open waits for that answer.
    pub(super) fn ft_journal_check(
        &mut self,
        path: &Path,
        encoding: Option<myedit_core::Encoding>,
        binary: Option<bool>,
    ) -> bool {
        if self.ft_write_busy(path) {
            // Its journal, if any, is the live one of that write-back.
            self.errors.push_back(format!(
                "Se está guardando un rango en «{}»: ábrelo cuando termine.",
                path.display()
            ));
            return true;
        }
        if !myedit_filetools::range::journal_path(path).exists() {
            return false;
        }
        if self.ft.restoring || self.dialog.is_some() {
            self.errors.push_back(format!(
                "«{}» tiene el diario de una escritura de rango que no terminó: puede contener bytes a medio escribir. Ciérralo y vuelve a abrirlo para restaurar el contenido anterior.",
                path.display()
            ));
            return false;
        }
        self.dialog = Some(Dialog::Journal {
            path: path.to_path_buf(),
            encoding,
            binary,
        });
        true
    }

    /// The answer to [`ft_journal_check`](Self::ft_journal_check): with
    /// `restore`, plays the journal back if the file still matches it
    /// (otherwise it is discarded with a warning); then opens the file.
    pub(super) fn ft_journal_answer(
        &mut self,
        path: PathBuf,
        encoding: Option<myedit_core::Encoding>,
        binary: Option<bool>,
        restore: bool,
    ) {
        if self.ft_write_busy(&path) {
            self.errors.push_back(format!(
                "Se está guardando un rango en «{}»: no se restaura ni se abre ahora; vuelve a abrirlo cuando termine.",
                path.display()
            ));
            return;
        }
        if restore {
            match recover_journal(&path) {
                Ok(Journal::Restored) => self.set_message(format!(
                    "Se ha restaurado el contenido de «{}» anterior a la escritura interrumpida",
                    path.display()
                )),
                Ok(Journal::Clean | Journal::None) => self.set_message(
                    "No había nada que restaurar: la escritura no llegó a empezar o terminó",
                ),
                Ok(Journal::Discarded(w)) => self.ft_warn(w),
                Err(e) => self.ft_error(format!("No se pudo restaurar: {e}")),
            }
        }
        self.open_path_now(path, encoding, binary);
    }

    // ---- split / combine -----------------------------------------------

    fn ft_start_split(&mut self, f: &SplitForm) {
        let parse_n = |s: &str| {
            s.trim()
                .replace(['.', ',', '_'], "")
                .parse::<u64>()
                .ok()
                .filter(|n| *n > 0)
        };
        let mode = match f.kind {
            SplitKind::Lines => match parse_n(&f.lines) {
                Some(n) => SplitMode::Lines(n),
                None => return self.ft_error("El número de líneas no es válido"),
            },
            SplitKind::Size => match parse_size(&f.size).filter(|n| *n > 0) {
                Some(n) => SplitMode::Size(n),
                None => return self.ft_error("El tamaño no es válido (ejemplos: 500 KB, 100 MB)"),
            },
            SplitKind::Parts => match parse_n(&f.parts).filter(|n| *n <= 100_000) {
                Some(n) => SplitMode::Parts(n as u32),
                None => return self.ft_error("El número de partes no es válido"),
            },
            SplitKind::Separator => SplitMode::Separator {
                pattern: f.sep.clone(),
                regex: f.sep_regex,
                case_sensitive: f.sep_case,
                place: f.sep_place,
            },
        };
        let mut o = SplitOptions::new(
            PathBuf::from(f.path.trim()),
            PathBuf::from(f.out_dir.trim()),
            mode,
        );
        o.name_pattern = f.pattern.clone();
        o.respect_lines = f.respect_lines;
        o.bom_every_part = f.bom_every_part;
        o.overwrite = f.overwrite;
        let name = o
            .input
            .file_name()
            .map_or(String::new(), |n| n.to_string_lossy().into_owned());
        self.ft.job = Some(spawn(format!("Dividiendo «{name}»"), move |p| {
            Out::Split(split_file(&o, p))
        }));
    }

    fn ft_start_combine(&mut self, f: &CombineForm) {
        let mut o = CombineOptions::new(f.files.clone(), PathBuf::from(f.output.trim()));
        o.separator = match f.sep_kind {
            1 => Separator::Newline,
            2 => Separator::Text(f.sep_text.clone()),
            _ => Separator::None,
        };
        o.ensure_newline = f.ensure_newline;
        o.target = (f.encoding > 0)
            .then(|| save_encodings().get(f.encoding - 1).copied())
            .flatten();
        o.bom = match f.bom {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        };
        o.overwrite = f.overwrite;
        let out = o.output.clone();
        let open = f.open_result;
        self.ft.job = Some(spawn("Combinando archivos", move |p| {
            Out::Combined(combine_files(&o, p).map(|r| (r, out)), open)
        }));
    }

    // ---- checksums / stats ---------------------------------------------

    fn ft_start_checksum(&mut self, src: HashSource, path: &str, algos: Vec<Algo>) {
        if let Some(Panel::Checksum(f)) = &mut self.ft.panel {
            f.results.clear();
        }
        match src {
            HashSource::File => {
                let p = PathBuf::from(path.trim());
                let label = format!("«{}»", p.display());
                self.ft.job = Some(spawn("Calculando sumas de comprobación", move |pr| {
                    Out::Hashes(label, hash_file(&p, None, &algos, pr))
                }));
            }
            HashSource::Document | HashSource::Selection => {
                let tab = &mut self.tabs[self.active];
                let sel = tab.ed.selection();
                let snap = tab.doc.snapshot();
                let (range, label) = if src == HashSource::Selection {
                    (
                        sel.clone(),
                        format!("Selección de {}", format::size(sel.end - sel.start)),
                    )
                } else {
                    (0..snap.len(), format!("Documento «{}»", tab.title()))
                };
                self.ft.job = Some(spawn("Calculando sumas de comprobación", move |pr| {
                    Out::Hashes(label, hash_snapshot(&snap, range, &algos, pr))
                }));
            }
        }
    }

    fn ft_start_stats(&mut self) {
        let tab = &mut self.tabs[self.active];
        let sel = tab.ed.selection();
        let snap = tab.doc.snapshot();
        self.ft.job = Some(spawn("Contando palabras y caracteres", move |p| {
            let all = stats_of(&snap, 0..snap.len(), p);
            Out::Stats(all.and_then(|a| {
                let s = if sel.is_empty() {
                    None
                } else {
                    Some(stats_of(&snap, sel, p)?)
                };
                Ok((a, s))
            }))
        }));
    }

    // ---- polling ---------------------------------------------------------

    /// Collects finished jobs. Called every frame.
    pub(super) fn ft_poll(&mut self, ctx: &Context) {
        if self.ft.job.is_some() || !self.ft.verifies.is_empty() {
            ctx.request_repaint_after(std::time::Duration::from_millis(80));
        }
        if let Some(job) = &self.ft.job {
            match job.rx.try_recv() {
                Ok(out) => {
                    self.ft.job = None;
                    self.ft_finished(out);
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.ft.job = None;
                    self.ft_error("La tarea terminó de forma inesperada");
                }
            }
        }
        let mut done = Vec::new();
        self.ft.verifies.retain(|j| match j.rx.try_recv() {
            Ok(o) => {
                done.push(o);
                false
            }
            Err(TryRecvError::Empty) => true,
            Err(TryRecvError::Disconnected) => false,
        });
        for o in done {
            self.ft_finished(o);
        }
        if !self.ft.write_queue.is_empty() {
            self.ft_start_queued_writes();
            ctx.request_repaint_after(std::time::Duration::from_millis(80));
        }
        // Temp files whose job finished.
        if self.ft.job.is_none()
            && !self.ft.verifies.iter().any(|j| j.write)
            && !self.ft.deferred_delete.is_empty()
        {
            for p in std::mem::take(&mut self.ft.deferred_delete) {
                let _ = fs::remove_file(&p);
            }
        }
    }

    fn ft_report(&mut self, r: ToolResult<String>) {
        match r {
            Ok(m) => self.set_message(m),
            Err(ToolError::Cancelled) => self.set_message("Operación cancelada"),
            Err(e) => self.ft_error(e),
        }
    }

    fn ft_finished(&mut self, out: Out) {
        match out {
            Out::Opened(Ok(o)) => self.ft_finish_open(o),
            Out::Opened(Err(e)) => {
                self.ft.open_macro = None;
                self.ft_report(Err(e))
            }
            Out::Split(r) => match r {
                Ok(rep) => {
                    let dir = rep.parts.first().and_then(|p| p.parent()).map(|p| p.display().to_string()).unwrap_or_default();
                    let first = rep.parts.first().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let last = rep.parts.last().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    self.dialog = Some(Dialog::Notice(format!(
                        "Archivo dividido en {} partes ({}).\n\nCarpeta: {dir}\nDe «{first}» a «{last}».",
                        format::num(rep.parts.len() as u64),
                        format::size(rep.bytes)
                    )));
                }
                Err(e) => self.ft_report(Err(e)),
            },
            Out::Combined(r, open) => match r {
                Ok((rep, out)) => {
                    self.set_message(format!(
                        "Combinados {} archivos en «{}» ({}, {}{})",
                        rep.files,
                        out.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned()),
                        format::size(rep.bytes),
                        rep.encoding.name(),
                        if rep.converted > 0 { format!(", {} convertidos", rep.converted) } else { String::new() }
                    ));
                    if open {
                        self.open_path(out);
                    }
                }
                Err(e) => self.ft_report(Err(e)),
            },
            Out::Hashes(label, r) => match r {
                Ok(res) => {
                    if let Some(Panel::Checksum(f)) = &mut self.ft.panel {
                        f.results = res;
                        f.label = label;
                    }
                }
                Err(e) => self.ft_report(Err(e)),
            },
            Out::Stats(r) => match r {
                Ok((d, s)) => {
                    if let Some(Panel::Stats(f)) = &mut self.ft.panel {
                        f.doc = Some(d);
                        f.selection = s;
                        f.error = None;
                    }
                }
                Err(e) => {
                    if let Some(Panel::Stats(f)) = &mut self.ft.panel {
                        f.error = Some(e.to_string());
                    }
                }
            },
            Out::WroteBack(tab, temp, r) => {
                let mut close = None;
                self.ft_apply_write(tab, &r);
                if let Some(i) = self.tab_index(tab) {
                    if let Some(info) = &mut self.tabs[i].range {
                        if std::mem::take(&mut info.close_after_write) && r.is_ok() {
                            close = Some(i);
                        }
                    }
                }
                if r.is_err() {
                    // The edits only exist in the range tab: never quit
                    // or close over them.
                    self.exiting = false;
                }
                if let Some(i) = close {
                    if !self.tabs[i].has_unsaved() {
                        self.close_tab(i);
                    }
                }
                let _ = temp;
                match r {
                    Ok(wb) => self.set_message(match wb.kind {
                        WriteBackKind::InPlace => format!(
                            "Rango guardado en el archivo original (bytes {}-{}, sobrescritos en el sitio)",
                            wb.range.start, wb.range.end
                        ),
                        WriteBackKind::Rewrite => format!(
                            "Rango guardado en el archivo original (ahora bytes {}-{}; el archivo se ha reescrito)",
                            wb.range.start, wb.range.end
                        ),
                    }),
                    Err(e) => self.ft_error(format!(
                        "No se pudo guardar el rango en el archivo original:\n{e}\n\nTus cambios siguen en la pestaña del rango."
                    )),
                }
            }
            Out::Verified(title, r) => match r {
                Ok(v) if v.matches => self.set_message(format!(
                    "Verificado «{title}»: coincide con el documento (SHA-256 {})",
                    &v.actual[..16]
                )),
                Ok(v) => self.ft_error(format!(
                    "La verificación de «{title}» ha fallado: {}.\n\nSHA-256 del documento: {}\nSHA-256 del archivo:   {}",
                    v.note.unwrap_or_else(|| "el contenido difiere".into()),
                    v.expected,
                    v.actual
                )),
                Err(ToolError::Cancelled) => {}
                Err(e) => self.ft_error(format!("No se pudo verificar «{title}»: {e}")),
            },
        }
    }

    // ---- saving ----------------------------------------------------------

    /// Ctrl+S on a range tab: refuse when read-only. Returns true when the
    /// save was handled here (nothing else to do).
    pub(super) fn ft_intercept_save(&mut self, idx: usize) -> bool {
        let Some(info) = &self.tabs[idx].range else {
            return false;
        };
        if info.kind == RangeKind::Fixed {
            self.set_message("La vista de ancho fijo es de solo lectura; usa «Guardar como…» para guardar una copia");
            return true;
        }
        if info.read_only {
            self.set_message(
                "El rango está en solo lectura: activa Archivo › Permitir editar el rango",
            );
            return true;
        }
        if info.writing {
            self.set_message("Ya se está guardando el rango en el archivo original");
            return true;
        }
        false
    }

    /// Called when a save of `tab` starts: keeps a snapshot to verify.
    pub(super) fn ft_before_save(&mut self, idx: usize) {
        if !self.settings.verify_after_save {
            return;
        }
        let tab = &mut self.tabs[idx];
        let snap = tab.doc.snapshot();
        self.ft.verify_snaps.insert(tab.id, snap);
    }

    /// Called after a save to a different path: the tab stops being a range.
    pub(super) fn ft_saved_as(&mut self, idx: usize) {
        if let Some(info) = self.tabs[idx].range.take() {
            self.ft.deferred_delete.push(info.temp);
        }
    }

    /// A save finished for these tabs.
    pub(super) fn ft_saved(&mut self, ids: Vec<u64>) {
        for id in ids {
            let Some(i) = self.tab_index(id) else {
                continue;
            };
            // Verify what was just written.
            if let Some(snap) = self.ft.verify_snaps.remove(&id) {
                if let Some(path) = self.tabs[i].doc.path().map(Path::to_path_buf) {
                    let (enc, bom) = (self.tabs[i].doc.encoding(), self.tabs[i].doc.has_bom());
                    let title = self.tabs[i].title();
                    self.ft
                        .verifies
                        .push(spawn(format!("Verificando «{title}»"), move |p| {
                            Out::Verified(title, verify_saved(&snap, &path, enc, bom, p))
                        }));
                }
            }
            // Write an edited range back into the original file: one
            // write-back per file at a time, the others wait their turn
            // (two ranges of one file and "Guardar todo").
            let tab = &mut self.tabs[i];
            if let Some(info) = &mut tab.range {
                if info.kind == RangeKind::Range && !info.writing {
                    info.writing = true;
                    let origin = info.origin.clone();
                    if self.ft_write_busy(&origin) {
                        self.ft.write_queue.push(id);
                    } else {
                        self.ft_start_write_back(i);
                    }
                }
            }
        }
    }

    /// The result of tab `id`'s write-back. Other range tabs of the same
    /// file taken from the version just overwritten follow it when the
    /// write did not touch their bytes (before it: same place; after it:
    /// moved by the change in length), so their own save still works.
    fn ft_apply_write(&mut self, id: u64, r: &ToolResult<WriteBack>) {
        let Some(i) = self.tab_index(id) else { return };
        let Some(info) = &mut self.tabs[i].range else {
            return;
        };
        info.writing = false;
        info.unwritten = r.is_err();
        let Ok(wb) = r else { return };
        let (old, old_stamp, origin) = (info.range.clone(), info.stamp, info.origin.clone());
        info.range = wb.range.clone();
        info.stamp = wb.stamp;
        let delta = (wb.range.end - wb.range.start) as i128 - (old.end - old.start) as i128;
        for (k, t) in self.tabs.iter_mut().enumerate() {
            let Some(o) = &mut t.range else { continue };
            if k == i || o.kind != RangeKind::Range || o.origin != origin || o.stamp != old_stamp {
                continue;
            }
            if o.range.end <= old.start {
                o.stamp = wb.stamp;
            } else if o.range.start >= old.end {
                let shift = |x: u64| (x as i128 + delta) as u64;
                o.range = shift(o.range.start)..shift(o.range.end);
                o.stamp = wb.stamp;
            }
        }
    }

    /// Opening a range of `path` (it may play a journal back) while a
    /// write-back into it runs: refused with a message. True if refused.
    fn ft_refuse_busy(&mut self, path: &Path) -> bool {
        let busy = self.ft_write_busy(path);
        if busy {
            self.ft_error(format!(
                "Se está guardando un rango en «{}»: ábrelo cuando termine.",
                path.display()
            ));
        }
        busy
    }

    /// The key two paths of one file share (resolved when it exists).
    fn ft_path_key(p: &Path) -> PathBuf {
        fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
    }

    /// A range write-back into `path` runs or waits in this window.
    pub(super) fn ft_write_busy(&self, path: &Path) -> bool {
        let key = Self::ft_path_key(path);
        let same = |p: &Path| Self::ft_path_key(p) == key;
        let running = self
            .ft
            .job
            .iter()
            .chain(&self.ft.verifies)
            .any(|j| j.write && j.target.as_deref().is_some_and(same));
        running
            || self.ft.write_queue.iter().any(|&id| {
                self.tab_index(id)
                    .and_then(|i| self.tabs[i].range.as_ref())
                    .is_some_and(|r| same(&r.origin))
            })
    }

    /// Starts the write-back of range tab `i` (with its current range and
    /// stamp: a queued one sees what the previous write-back left).
    fn ft_start_write_back(&mut self, i: usize) {
        let id = self.tabs[i].id;
        let Some(info) = &self.tabs[i].range else {
            return;
        };
        let (origin, range, st, temp) = (
            info.origin.clone(),
            info.range.clone(),
            info.stamp,
            info.temp.clone(),
        );
        let name = origin
            .file_name()
            .map_or(String::new(), |n| n.to_string_lossy().into_owned());
        let target = origin.clone();
        let mut j = spawn(format!("Guardando el rango en «{name}»"), move |p| {
            Out::WroteBack(id, temp.clone(), write_back(&origin, range, &st, &temp, p))
        });
        j.write = true;
        j.target = Some(target);
        if self.ft.job.is_some() {
            // Run it right away on its own (writes are rare and short).
            self.ft.verifies.push(j);
        } else {
            self.ft.job = Some(j);
        }
    }

    /// Starts the queued write-backs whose file is free again.
    fn ft_start_queued_writes(&mut self) {
        let queue = std::mem::take(&mut self.ft.write_queue);
        for id in queue {
            let Some(i) = self.tab_index(id) else {
                continue;
            };
            let Some(origin) = self.tabs[i].range.as_ref().map(|r| r.origin.clone()) else {
                continue;
            };
            let key = Self::ft_path_key(&origin);
            let running = self.ft.job.iter().chain(&self.ft.verifies).any(|j| {
                j.write && j.target.as_deref().map(Self::ft_path_key) == Some(key.clone())
            });
            if running {
                self.ft.write_queue.push(id);
            } else {
                self.ft_start_write_back(i);
            }
        }
    }

    /// "Verificar archivo guardado" command.
    pub(super) fn ft_verify_now(&mut self) {
        let tab = &mut self.tabs[self.active];
        let Some(path) = tab.doc.path().map(Path::to_path_buf) else {
            return self.set_message("El documento no tiene archivo en disco");
        };
        if tab.doc.is_dirty() {
            return self
                .set_message("El documento tiene cambios sin guardar: guarda antes de verificar");
        }
        if tab.doc.is_saving() {
            return self.set_message("Espera a que termine el guardado");
        }
        let (enc, bom) = (tab.doc.encoding(), tab.doc.has_bom());
        let title = tab.title();
        let snap = tab.doc.snapshot();
        self.ft
            .verifies
            .push(spawn(format!("Verificando «{title}»"), move |p| {
                Out::Verified(title, verify_saved(&snap, &path, enc, bom, p))
            }));
    }

    // ---- closing ---------------------------------------------------------

    /// Before a tab is removed: takes its range info.
    pub(super) fn ft_take_range(&mut self, idx: usize) -> Option<RangeInfo> {
        let id = self.tabs[idx].id;
        self.ft.verify_snaps.remove(&id);
        self.ft.doc_lang.remove(&id);
        self.tabs[idx].range.take()
    }

    /// After the tab was removed (its document closed): deletes the temp copy.
    pub(super) fn ft_release(&mut self, info: Option<RangeInfo>) {
        if let Some(i) = info {
            if self.ft.job.is_some() || i.writing {
                self.ft.deferred_delete.push(i.temp);
            } else {
                let _ = fs::remove_file(&i.temp);
            }
        }
    }

    /// A save of a range tab that should close it ([`Tab::close_after_save`])
    /// finished: the tab stays open until its write-back into the original
    /// succeeds. True when the close is deferred.
    pub(super) fn ft_defer_close(tab: &mut Tab) -> bool {
        match &mut tab.range {
            Some(info) if info.kind == RangeKind::Range => {
                info.close_after_write = true;
                true
            }
            _ => false,
        }
    }

    /// Closing the window waits for range write-backs and file tool jobs
    /// (verifications are cancelled: nobody would see their result). True
    /// while something still runs; shows what it waits for.
    pub(super) fn ft_close_wait(&mut self, ctx: &Context) -> bool {
        for j in &self.ft.verifies {
            if !j.write {
                j.progress.cancel();
            }
        }
        let job = self
            .ft
            .job
            .iter()
            .chain(self.ft.verifies.iter())
            .max_by_key(|j| j.write);
        let writing = self
            .tabs
            .iter()
            .any(|t| t.range.as_ref().is_some_and(|r| r.writing));
        if job.is_none() && !writing {
            return false;
        }
        let what = job.map_or_else(
            || "Guardando el rango en el archivo original".to_string(),
            |j| format!("{} ({:.0} %)", j.title, j.progress.fraction() * 100.0),
        );
        self.set_message(format!("Esperando a que termine antes de cerrar: {what}…"));
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
        true
    }

    /// Temp copies of the range tabs still open at exit that the session
    /// reopens (hot exit / restore session): they must survive.
    fn ft_kept_temps(&self) -> Vec<PathBuf> {
        if !(self.hot_exit() || self.settings.workspace.restore_session) {
            return Vec::new();
        }
        self.tabs
            .iter()
            .filter_map(|t| t.range.as_ref())
            .filter(|r| r.kind == RangeKind::Range)
            .map(|r| r.temp.clone())
            .collect()
    }

    /// The window is going away: blocks until every range write-back has
    /// finished (other jobs are cancelled first), then removes the temp
    /// copies the session does not reopen.
    pub(super) fn ft_on_exit(&mut self) {
        for j in self.ft.job.iter().chain(self.ft.verifies.iter()) {
            if !j.write {
                j.progress.cancel();
            }
        }
        for j in self
            .ft
            .job
            .take()
            .into_iter()
            .chain(std::mem::take(&mut self.ft.verifies))
        {
            if let Ok(Out::WroteBack(id, _, r)) = j.rx.recv() {
                self.ft_apply_write(id, &r);
            }
        }
        // Queued write-backs, one after another.
        while !self.ft.write_queue.is_empty() {
            self.ft_start_queued_writes();
            for j in self
                .ft
                .job
                .take()
                .into_iter()
                .chain(std::mem::take(&mut self.ft.verifies))
            {
                if let Ok(Out::WroteBack(id, _, r)) = j.rx.recv() {
                    self.ft_apply_write(id, &r);
                }
            }
        }
        let keep = self.ft_kept_temps();
        let roots = self.ft.temp_root.iter().chain(&self.ft.adopted_roots);
        for root in roots {
            if !keep.iter().any(|k| k.starts_with(root)) {
                // Documents still open keep their files open: removal of
                // those fails harmlessly on Windows.
                let _ = fs::remove_dir_all(root);
                continue;
            }
            for d in fs::read_dir(root).into_iter().flatten().flatten() {
                let d = d.path();
                if !keep.iter().any(|k| k.starts_with(&d)) {
                    let _ = fs::remove_dir_all(&d);
                }
            }
        }
    }

    /// After the session was restored: removes range temp folders of
    /// earlier runs nobody will reopen (older than a week, process gone,
    /// not used by a tab of this window).
    pub(super) fn ft_sweep_stale_temps(&self) {
        let mut keep: Vec<PathBuf> = self.ft.adopted_roots.clone();
        keep.extend(self.ft.temp_root.clone());
        keep.extend(
            self.tabs
                .iter()
                .filter_map(|t| t.range.as_ref())
                .map(|r| r.temp.clone()),
        );
        sweep_stale_range_dirs(
            &std::env::temp_dir(),
            &keep,
            std::time::Duration::from_secs(7 * 24 * 3600),
        );
    }

    /// A range tab reopened from the session (tab `idx`, its working copy
    /// already loaded): it is a range of its original again. When the
    /// original changed meanwhile (or is gone) the write-back target is
    /// kept, so saving refuses to overwrite it, and the user is warned.
    pub(super) fn ft_restore_range(&mut self, idx: usize, s: &crate::session::RangeState) {
        let Some(temp) = self.tabs[idx].doc.path().map(Path::to_path_buf) else {
            return;
        };
        // The working copy lives in an earlier run's temp folder
        // (<temp>/myedit-ranges-<pid>-<id>/<n>/<file>): cleaned at exit.
        if let Some(root) = temp.parent().and_then(Path::parent) {
            let ours = root
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("myedit-ranges-"));
            if ours
                && root.parent() == Some(std::env::temp_dir().as_path())
                && !self.ft.adopted_roots.iter().any(|r| r == root)
            {
                self.ft.adopted_roots.push(root.to_path_buf());
            }
        }
        let info = RangeInfo::from_state(s, temp);
        let now = stamp(&info.origin).ok();
        let same = now.is_some_and(|n| {
            n.len == info.stamp.len && n.modified.and_then(mtime_ns) == s.origin_mtime_ns
        });
        if !same {
            self.errors.push_back(format!(
                "El archivo original del rango «{}» (bytes {}-{}) ha cambiado o ya no existe desde la última sesión.\n\nLa pestaña conserva el rango y sus cambios, pero no se guardarán en el original para no pisarlo: usa «Guardar como…» para guardar una copia o vuelve a abrir el rango.",
                info.origin.display(),
                info.range.start,
                info.range.end
            ));
        }
        self.tabs[idx].range = Some(info);
    }

    /// A range tab of the session could not be reopened (its working copy
    /// is gone): never silently.
    pub(super) fn ft_range_not_restored(&mut self, s: &crate::session::RangeState) {
        self.errors.push_back(format!(
            "No se pudo volver a abrir el rango (bytes {}-{}) de «{}»: falta su copia de trabajo. El archivo original no se ha modificado; vuelve a abrir el rango con Archivo › Abrir rango de archivo.",
            s.start,
            s.end,
            s.origin.display()
        ));
    }

    /// Status bar text for a range tab.
    pub(super) fn ft_status_hint(ui: &mut Ui, tab: &Tab) {
        let Some(info) = &tab.range else { return };
        let name = info
            .origin
            .file_name()
            .map_or(String::new(), |n| n.to_string_lossy().into_owned());
        let (text, tip) = match info.kind {
            RangeKind::Range => (
                format!(
                    "RANGO {}-{}{}",
                    format::num(info.range.start),
                    format::num(info.range.end),
                    if info.read_only {
                        " · solo lectura"
                    } else {
                        ""
                    }
                ),
                format!(
                    "Parte del archivo «{}» (bytes {} a {} de su contenido)",
                    info.origin.display(),
                    info.range.start,
                    info.range.end
                ),
            ),
            RangeKind::Fixed => (
                "ANCHO FIJO · solo lectura".to_string(),
                format!("Vista de «{name}» cortada en líneas de ancho fijo"),
            ),
        };
        ui.label(
            RichText::new(text)
                .strong()
                .color(ui.visuals().warn_fg_color),
        )
        .on_hover_text(tip);
    }

    // ---- spell check -----------------------------------------------------

    /// Recomputes the underlines of the visible text when needed.
    pub(super) fn ft_update_squiggles(&mut self, ctx: &Context) {
        if !self.settings.spell_enabled {
            self.ft.squiggles.clear();
            self.ft.cache = None;
            return;
        }
        let tab = &self.tabs[self.active];
        let Some((vid, vis)) = self.ft.visible.clone() else {
            return;
        };
        if vid != tab.id {
            self.ft.squiggles.clear();
            return;
        }
        let lang = self.ft_lang_of(tab.id);
        let version = tab.doc.version();
        let rev = self.ft.dict_rev;
        let fresh = self.ft.cache.as_ref().is_some_and(|c| {
            c.tab == vid && c.version == version && c.range == vis && c.lang == lang && c.rev == rev
        });
        let tab = &self.tabs[self.active];
        if !fresh {
            let a = vis.start;
            let mut b = vis.end.min(a + SPELL_WINDOW);
            while b > a && !tab.doc.is_char_boundary(b) {
                b -= 1;
            }
            let bytes = tab.doc.bytes(a..b);
            let path = tab.doc.path().map(Path::to_path_buf);
            if self.ft.speller(&lang).is_none() {
                if let Some(e) = self.ft.failed(&lang).map(str::to_string) {
                    self.settings.spell_enabled = false;
                    self.ft.spellers.remove(&lang);
                    self.set_message(e);
                } else {
                    ctx.request_repaint_after(std::time::Duration::from_millis(100));
                }
                return;
            }
            let Some(sp) = self.ft.speller(&lang) else {
                return;
            };
            let all = match String::from_utf8_lossy(&bytes) {
                std::borrow::Cow::Borrowed(text) => {
                    spell::find_misspellings(sp, text, path.as_deref())
                        .into_iter()
                        .map(|r| a + r.start as u64..a + r.end as u64)
                        .collect()
                }
                // Invalid bytes: offsets would not match.
                std::borrow::Cow::Owned(_) => Vec::new(),
            };
            self.ft.cache = Some(SpellCache {
                tab: vid,
                version,
                range: vis,
                lang,
                rev,
                all,
            });
            self.ft.squiggle_caret = None;
        }
        // The word being typed (touching the caret) is not underlined.
        let sel = self.tabs[self.active].ed.selection();
        let caret = if sel.is_empty() {
            Some(sel.start)
        } else {
            None
        };
        if self.ft.squiggle_caret != Some(caret.unwrap_or(u64::MAX)) || !fresh {
            if let Some(c) = &self.ft.cache {
                self.ft.squiggles = c
                    .all
                    .iter()
                    .filter(|r| !caret.is_some_and(|p| r.start <= p && p <= r.end))
                    .cloned()
                    .collect();
            }
            self.ft.squiggle_caret = Some(caret.unwrap_or(u64::MAX));
        }
    }

    /// Records the viewport and opens the suggestions popup on right click.
    pub(super) fn ft_editor_output(&mut self, ctx: &Context, out: &EditorOutput) {
        if let Some(v) = &out.visible {
            let id = self.tabs[self.active].id;
            let changed = self
                .ft
                .visible
                .as_ref()
                .is_none_or(|(i, r)| *i != id || r != v);
            if changed {
                self.ft.visible = Some((id, v.clone()));
                if self.settings.spell_enabled {
                    ctx.request_repaint();
                }
            }
        }
        if let Some(off) = out.right_click {
            if self.settings.spell_enabled {
                let pos = ctx.input(|i| i.pointer.latest_pos()).unwrap_or(Pos2::ZERO);
                self.ft_open_popup(off, pos);
            }
        }
    }

    /// The spelling suggestions popup is open.
    pub(super) fn ft_popup_open(&self) -> bool {
        self.ft.popup.is_some()
    }

    fn ft_open_popup(&mut self, off: u64, pos: Pos2) {
        let tab = &self.tabs[self.active];
        let id = tab.id;
        let lang = self.ft_lang_of(id);
        let Some(r) = self.ft.cache.as_ref().and_then(|c| {
            c.all
                .iter()
                .find(|r| r.start <= off && off <= r.end)
                .cloned()
        }) else {
            self.ft.popup = None;
            return;
        };
        let version = tab.doc.version();
        let word = tab.doc.text(r.clone()).into_owned();
        let Some(sp) = self.ft.speller(&lang) else {
            return;
        };
        let suggestions = sp.suggest(&word);
        self.ft.popup = Some(SpellPopup {
            tab: id,
            version,
            range: r,
            word,
            suggestions,
            pos,
            lang,
        });
    }

    /// "Sugerencias ortográficas" at the caret.
    pub(super) fn ft_suggest_at_caret(&mut self, ctx: &Context) {
        if !self.settings.spell_enabled {
            return self.set_message(
                "Activa el corrector ortográfico (Herramientas › Corrector ortográfico)",
            );
        }
        let caret = self.tabs[self.active].ed.caret();
        // Include words that touch the caret even if they were not underlined.
        let before = self.ft.squiggle_caret.take();
        let _ = before;
        self.ft_update_squiggles(ctx);
        let pos = ctx.content_rect().center();
        self.ft_open_popup(caret, pos);
        if self.ft.popup.is_none() {
            self.set_message("No hay ninguna palabra mal escrita en el cursor");
        }
    }

    fn ft_popup(&mut self, ctx: &Context) {
        let Some(p) = &self.ft.popup else { return };
        let mut action: Option<PopupAct> = None;
        let area = egui::Area::new(Id::unique("ft-spell-popup"))
            .order(egui::Order::Foreground)
            .fixed_pos(p.pos)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_min_width(190.0);
                    ui.label(RichText::new(format!("«{}»", p.word)).strong());
                    if p.suggestions.is_empty() {
                        ui.label(RichText::new("Sin sugerencias").weak());
                    }
                    for s in &p.suggestions {
                        if ui.button(s).clicked() {
                            action = Some(PopupAct::Replace(s.clone()));
                        }
                    }
                    ui.separator();
                    if ui.button("Agregar al diccionario").clicked() {
                        action = Some(PopupAct::Add);
                    }
                    if ui.button("Ignorar").clicked() {
                        action = Some(PopupAct::Ignore);
                    }
                });
            });
        let clicked_outside =
            ctx.input(|i| i.pointer.any_pressed()) && !area.response.contains_pointer();
        let esc = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        if let Some(a) = action {
            self.ft_popup_action(a);
        } else if clicked_outside || esc {
            self.ft.popup = None;
        }
    }

    fn ft_popup_action(&mut self, a: PopupAct) {
        let Some(p) = self.ft.popup.take() else {
            return;
        };
        match a {
            PopupAct::Replace(s) => {
                let Some(i) = self.tab_index(p.tab) else {
                    return;
                };
                let tab = &mut self.tabs[i];
                if tab.doc.version() != p.version {
                    return self
                        .set_message("El texto ha cambiado; vuelve a abrir las sugerencias");
                }
                if tab.lock_reason(false).is_some() {
                    return self.set_message("El documento no se puede editar ahora");
                }
                tab.doc.break_undo_coalescing();
                match tab.doc.replace(p.range.clone(), &s) {
                    Ok(()) => {
                        tab.ed
                            .set_caret(&mut tab.doc, p.range.start + s.len() as u64, false);
                        tab.clear_matches();
                        self.editor_output(EditorOutput {
                            edited: true,
                            ..Default::default()
                        });
                    }
                    Err(e) => self.set_message(crate::editor::edit_error_text(e)),
                }
            }
            PopupAct::Add => {
                let r = self
                    .ft
                    .speller_mut(&p.lang)
                    .map(|s| s.add_user_word(&p.word));
                match r {
                    Some(Ok(())) => {
                        self.ft.dict_rev += 1;
                        self.set_message(format!("«{}» añadida al diccionario personal", p.word));
                    }
                    Some(Err(e)) => {
                        self.ft_error(format!("No se pudo guardar el diccionario personal: {e}"))
                    }
                    None => {}
                }
            }
            PopupAct::Ignore => {
                if let Some(s) = self.ft.speller_mut(&p.lang) {
                    s.ignore(&p.word);
                    self.ft.dict_rev += 1;
                    self.set_message(format!("«{}» se ignorará hasta cerrar el programa", p.word));
                }
            }
        }
    }

    fn ft_next_error(&mut self, ctx: &Context) {
        if !self.settings.spell_enabled {
            return self.set_message(
                "Activa el corrector ortográfico (Herramientas › Corrector ortográfico)",
            );
        }
        self.ft_update_squiggles(ctx);
        let caret = self.tabs[self.active].ed.selection().end;
        let next = self.ft.cache.as_ref().and_then(|c| {
            c.all
                .iter()
                .find(|r| r.start > caret)
                .or_else(|| c.all.first())
                .cloned()
        });
        match next {
            Some(r) => {
                let tab = &mut self.tabs[self.active];
                tab.ed.select(&mut tab.doc, r);
                self.focus_editor = true;
            }
            None => self.set_message("No hay errores ortográficos en el texto visible"),
        }
    }

    fn ft_toggle_spell(&mut self) {
        self.settings.spell_enabled = !self.settings.spell_enabled;
        self.settings.save();
        self.ft.popup = None;
        self.ft.squiggles.clear();
        self.ft.cache = None;
        if self.settings.spell_enabled {
            let l = self.ft_lang_of(self.tabs[self.active].id);
            self.set_message(format!(
                "Corrector ortográfico activado ({l}); solo se revisa el texto visible"
            ));
        } else {
            self.set_message("Corrector ortográfico desactivado");
        }
    }

    fn ft_set_language(&mut self, code: &str) {
        let id = self.tabs[self.active].id;
        self.ft.doc_lang.insert(id, code.to_string());
        self.settings.spell_lang = code.to_string();
        self.settings.save();
        self.ft.cache = None;
        self.ft.popup = None;
    }

    fn ft_dictionary_folder(&mut self) {
        let Some(dir) = dict_dir() else {
            return self.set_message("No se encontró la carpeta de configuración");
        };
        let _ = fs::create_dir_all(&dir);
        self.ft.refresh_languages();
        let _ = &self.ft.langs;
        #[cfg(windows)]
        let r = std::process::Command::new("explorer").arg(&dir).spawn();
        #[cfg(not(windows))]
        let r = std::process::Command::new("xdg-open").arg(&dir).spawn();
        if r.is_err() {
            self.set_message(format!("Carpeta de diccionarios: {}", dir.display()));
        } else {
            self.set_message(
                "Copia aquí pares <idioma>.aff y <idioma>.dic (formato Hunspell) y reabre el menú",
            );
        }
    }
}

enum PopupAct {
    Replace(String),
    Add,
    Ignore,
}

// ----------------------------------------------------------------------
// Commands
// ----------------------------------------------------------------------

fn has_range(a: &MyEditApp) -> Result<(), &'static str> {
    match &a.tabs[a.active].range {
        Some(r) if r.kind == RangeKind::Range => Ok(()),
        _ => Err("La pestaña no es un rango de archivo"),
    }
}

fn not_busy(a: &MyEditApp) -> Result<(), &'static str> {
    if a.ft.job.is_some() || a.ft.verifies.iter().any(|j| j.write) {
        Err("Hay otra tarea de archivos en curso")
    } else {
        Ok(())
    }
}

pub(super) fn register(r: &mut AppRegistry) {
    let f = Menu::Archivo;
    let t = Menu::Herramientas;
    r.add(
        Command::new(
            "file.open_range",
            "Abrir rango de archivo…",
            f,
            |a: &mut MyEditApp, _| a.ft_open_panel("range"),
        )
        .tooltip("Abre solo un rango de bytes o de líneas de un archivo enorme")
        .enabled(not_busy)
        .menu(11),
    );
    r.add(
        Command::new(
            "file.open_advanced",
            "Abrir avanzado (líneas de ancho fijo)…",
            f,
            |a: &mut MyEditApp, _| a.ft_open_panel("advanced"),
        )
        .tooltip("Muestra un archivo sin saltos de línea cortado cada N bytes")
        .enabled(not_busy)
        .menu(11),
    );
    r.add(
        Command::new(
            "file.range_edit",
            "Permitir editar el rango",
            f,
            |a: &mut MyEditApp, _| {
                if let Some(i) = &mut a.tabs[a.active].range {
                    i.read_only = !i.read_only;
                }
            },
        )
        .enabled(has_range)
        .checked(|a| {
            a.tabs[a.active]
                .range
                .as_ref()
                .is_some_and(|r| !r.read_only)
        })
        .menu(20),
    );
    r.add(
        Command::new(
            "file.verify_after_save",
            "Verificar tras guardar",
            f,
            |a: &mut MyEditApp, _| {
                a.settings.verify_after_save = !a.settings.verify_after_save;
                a.settings.save();
            },
        )
        .tooltip("Vuelve a leer el archivo tras guardar y compara su contenido con el documento")
        .checked(|a| a.settings.verify_after_save)
        .menu(20),
    );
    r.add(
        Command::new(
            "file.verify_now",
            "Verificar el archivo guardado",
            f,
            |a: &mut MyEditApp, _| a.ft_verify_now(),
        )
        .menu(20),
    );
    r.add(
        Command::new(
            "file.split",
            "Dividir archivo…",
            f,
            |a: &mut MyEditApp, _| a.ft_open_panel("split"),
        )
        .enabled(not_busy)
        .menu(25),
    );
    r.add(
        Command::new(
            "file.combine",
            "Combinar archivos…",
            f,
            |a: &mut MyEditApp, _| a.ft_open_panel("combine"),
        )
        .enabled(not_busy)
        .menu(25),
    );
    r.add(
        Command::new(
            "tools.checksum",
            "Sumas de comprobación (MD5, SHA, CRC32)…",
            t,
            |a: &mut MyEditApp, _| a.ft_open_panel("checksum"),
        )
        .menu(30),
    );
    r.add(
        Command::new(
            "tools.word_count",
            "Contar palabras y caracteres…",
            t,
            |a: &mut MyEditApp, _| a.ft_open_panel("stats"),
        )
        .menu(30),
    );
    const SPELL: &str = "Corrector ortográfico";
    r.add(
        Command::new(
            "tools.spell_toggle",
            "Corrector ortográfico",
            t,
            |a: &mut MyEditApp, _| a.ft_toggle_spell(),
        )
        .keys(&["F7"])
        .checked(|a| a.settings.spell_enabled)
        .menu(35)
        .submenu(SPELL),
    );
    r.add(
        Command::new(
            "tools.spell_next",
            "Siguiente error ortográfico",
            t,
            |a: &mut MyEditApp, ctx| a.ft_next_error(ctx),
        )
        .keys(&["Alt+F7"])
        .menu(35)
        .submenu(SPELL),
    );
    r.add(
        Command::new(
            "tools.spell_suggest",
            "Sugerencias para la palabra del cursor",
            t,
            |a: &mut MyEditApp, ctx| a.ft_suggest_at_caret(ctx),
        )
        .keys(&["Shift+F7"])
        .menu(35)
        .submenu(SPELL),
    );
    r.add_widget(t, Some(SPELL), 36, |a: &mut MyEditApp, ui: &mut Ui| {
        ui.label(RichText::new("Idioma del documento").small().weak());
        let cur = a.ft_lang_of(a.tabs[a.active].id);
        let langs = a.ft.langs.clone();
        let mut chosen = None;
        for l in &langs {
            let label = if l.user {
                format!("{} ({})", l.name, l.code)
            } else {
                l.name.clone()
            };
            if ui.radio(l.code == cur, label).clicked() {
                chosen = Some(l.code.clone());
            }
        }
        if let Some(c) = chosen {
            a.ft_set_language(&c);
            ui.close();
        }
    });
    r.add(
        Command::new(
            "tools.spell_folder",
            "Carpeta de diccionarios del usuario…",
            t,
            |a: &mut MyEditApp, _| a.ft_dictionary_folder(),
        )
        .menu(37)
        .submenu(SPELL),
    );
}
