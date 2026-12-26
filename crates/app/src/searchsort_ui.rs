//! Search modes and sort tools of the app: the find bar's mode menu
//! (number range, approximate text, warning characters, advanced regex
//! engine and its options), "Caracteres de aviso" navigation, "Lote de
//! búsquedas y reemplazos", "Ordenación avanzada" (several keys) and
//! "Duplicados avanzado" (options, delete or bookmark them).
//!
//! Child module of `app`. Commands are registered from [`register`]; the
//! per-frame work is [`MyEditApp::ss_frame`] and the windows are drawn by
//! [`MyEditApp::ss_windows`].

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;

use eframe::egui::{self, Context, RichText, TextEdit, Ui};
use myedit_core::transform::dups::DupFinder;
use myedit_core::transform::{lines_range, DupOptions, Field, KeyDef, SortKey, SortSpec};
use myedit_core::{Document, LoadState, Matcher, SearchQuery};

use super::app_commands::AppRegistry;
use super::MyEditApp;
use crate::commands::{Command, Menu, Scope};
use crate::find::{FindKind, Search};
use crate::format;
use crate::transforms_ui::SortSettings;

/// Submenus.
const MODES: &str = "Modo de búsqueda";
const WARNINGS: &str = "Caracteres de aviso";
const SORT_MENU: &str = "Ordenar y quitar duplicados";
/// Keys of "Ordenación avanzada" at most.
pub const MAX_SORT_KEYS: usize = 8;

/// One row of "Lote de búsquedas y reemplazos".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BatchRow {
    pub find: String,
    pub replace: String,
    pub regex: bool,
}

/// How a key of the advanced sort picks its text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FieldKind {
    #[default]
    Whole,
    Column,
    Word,
    Chars,
}

/// One key of "Ordenación avanzada" as edited in the window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyRow {
    pub key: SortKey,
    pub field: FieldKind,
    pub delimiter: String,
    /// Column / word number, or first character (1-based).
    pub index: usize,
    /// Characters (0: to the end of the line).
    pub len: usize,
    pub descending: bool,
    pub ignore_case: bool,
}

impl Default for KeyRow {
    fn default() -> Self {
        KeyRow {
            key: SortKey::Natural,
            field: FieldKind::Whole,
            delimiter: ",".into(),
            index: 1,
            len: 0,
            descending: false,
            ignore_case: true,
        }
    }
}

impl KeyRow {
    fn def(&self) -> KeyDef {
        let field = match self.field {
            FieldKind::Whole => Field::Whole,
            FieldKind::Column => Field::Column {
                delimiter: unescape_delimiter(&self.delimiter),
                index: self.index.max(1),
            },
            FieldKind::Word => Field::Word(self.index.max(1)),
            FieldKind::Chars => Field::Chars {
                start: self.index.max(1),
                len: self.len,
            },
        };
        KeyDef {
            descending: self.descending,
            ignore_case: self.ignore_case,
            ..KeyDef::new(self.key, field)
        }
    }
}

/// `\t` in a delimiter is a tab.
fn unescape_delimiter(d: &str) -> String {
    d.replace("\\t", "\t")
}

/// Sort keys offered by "Ordenación avanzada" with their Spanish names.
pub const SORT_KEYS: [(SortKey, &str); 13] = [
    (SortKey::Alpha, "Alfabético (código)"),
    (SortKey::Locale, "Alfabético regional"),
    (SortKey::LocaleEs, "Alfabético español (ñ)"),
    (SortKey::Natural, "Natural (a2 antes que a10)"),
    (SortKey::Numeric, "Numérico"),
    (SortKey::Length, "Longitud"),
    (SortKey::Words, "Número de palabras"),
    (SortKey::Date, "Fecha y hora"),
    (SortKey::Ipv4, "Dirección IPv4"),
    (SortKey::Ipv6, "Dirección IPv6"),
    (SortKey::Frequency, "Frecuencia (solo primera clave)"),
    (
        SortKey::Similarity,
        "Similitud con la línea del cursor (solo primera clave)",
    ),
    (SortKey::Group, "Agrupar similares (solo primera clave)"),
];

fn key_label(k: SortKey) -> &'static str {
    SORT_KEYS
        .iter()
        .find(|(x, _)| *x == k)
        .map_or("?", |(_, l)| l)
}

/// The spec of the advanced sort, or why it is not valid.
pub fn spec_of(rows: &[KeyRow]) -> Result<SortSpec, String> {
    if rows.is_empty() {
        return Err("Añada al menos una clave".into());
    }
    if let Some(i) = rows.iter().skip(1).position(|r| r.key.is_decorated()) {
        return Err(format!(
            "La clave {} ({}) solo puede ser la primera",
            i + 2,
            key_label(rows[i + 1].key)
        ));
    }
    if rows
        .iter()
        .any(|r| r.field == FieldKind::Column && unescape_delimiter(&r.delimiter).is_empty())
    {
        return Err("Indique el separador de columnas".into());
    }
    let defs: Vec<KeyDef> = rows.iter().map(KeyRow::def).collect();
    Ok(SortSpec::from_keys(&defs))
}

/// The search of "Buscar todas" over every row of a batch: one regex with
/// the rows as alternatives (literal rows escaped).
pub fn batch_search(
    rows: &[BatchRow],
    match_case: bool,
    whole_word: bool,
) -> Result<Search, String> {
    let alts: Vec<String> = rows
        .iter()
        .filter(|r| !r.find.is_empty())
        .map(|r| {
            if r.regex {
                format!("(?:{})", r.find)
            } else {
                regex::escape(&r.find)
            }
        })
        .collect();
    if alts.is_empty() {
        return Err("El lote no tiene ninguna búsqueda".into());
    }
    let s = Search {
        query: alts.join("|"),
        regex: true,
        match_case,
        whole_word,
        ..Search::default()
    };
    s.matcher()?;
    Ok(s)
}

/// The searches of "Reemplazar todo" of a batch, in order, each one
/// checked (an invalid row stops the whole batch before any change).
pub fn batch_replaces(
    rows: &[BatchRow],
    match_case: bool,
    whole_word: bool,
) -> Result<Vec<Search>, String> {
    let mut out = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        if r.find.is_empty() {
            continue;
        }
        let s = Search {
            query: r.find.clone(),
            replacement: r.replace.clone(),
            regex: r.regex,
            match_case,
            whole_word,
            ..Search::default()
        };
        s.matcher().map_err(|e| format!("Fila {}: {e}", i + 1))?;
        out.push(s);
    }
    if out.is_empty() {
        return Err("El lote no tiene ninguna búsqueda".into());
    }
    Ok(out)
}

/// Status text of a found warning character (the match `r`).
pub fn describe_warning(doc: &Document, r: Range<u64>) -> String {
    let lo = r.start.saturating_sub(4);
    let hi = (r.end + 4).min(doc.byte_len());
    let bytes = doc.bytes(lo..hi);
    let at = (r.start - lo) as usize;
    match myedit_core::warnchars::find_warning(&bytes, at) {
        Some((s, e, kind)) if s == at => myedit_core::warnchars::describe(&bytes[s..e], kind),
        _ => "Carácter de aviso".into(),
    }
}

/// "Marcar las líneas duplicadas" running on a snapshot.
pub struct DupJob {
    tab: u64,
    version: u64,
    rx: mpsc::Receiver<Option<Vec<u64>>>,
    cancel: Arc<AtomicBool>,
}

impl DupJob {
    /// Finds the duplicate lines of `range` (whole lines) of `doc`.
    fn spawn(
        ctx: &Context,
        doc: &mut Document,
        tab: u64,
        range: Range<u64>,
        opts: DupOptions,
    ) -> Result<DupJob, String> {
        let first = doc
            .line_of_offset(range.start)
            .ok_or("El documento aún se está indexando")?;
        let snap = doc.snapshot();
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let c = Arc::clone(&cancel);
        let ctx = ctx.clone();
        thread::Builder::new()
            .name("myedit-dups".into())
            .spawn(move || {
                let mut f = DupFinder::new(opts);
                let done = snap.for_each_line(range, Some(&c), None, |_, line| {
                    let body = line
                        .strip_suffix(b"\n")
                        .map_or(line, |b| b.strip_suffix(b"\r").unwrap_or(b));
                    f.push(&String::from_utf8_lossy(body));
                    true
                });
                let lines = done.then(|| f.finish().lines().iter().map(|l| l + first).collect());
                let _ = tx.send(lines);
                ctx.request_repaint();
            })
            .map_err(|e| e.to_string())?;
        Ok(DupJob {
            tab,
            version: doc.version(),
            rx,
            cancel,
        })
    }
}

impl Drop for DupJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// State of the search modes and sort tools (shared by all tabs).
pub struct SearchSortUi {
    /// Last advanced sort and duplicate options, passed to the sort
    /// commands.
    pub sort: SortSettings,
    pub sort_open: bool,
    pub keys: Vec<KeyRow>,
    sort_error: Option<String>,
    pub dups_open: bool,
    pub batch_open: bool,
    pub batch: Vec<BatchRow>,
    pub batch_case: bool,
    pub batch_word: bool,
    batch_error: Option<String>,
    /// Remaining searches of a running batch replace and its size.
    pub batch_queue: VecDeque<Search>,
    batch_total: usize,
    pub dup_job: Option<DupJob>,
    /// The running "find next" looks for warning characters.
    pub warn_find: bool,
    /// Matcher of the running "find next" (its runtime error is shown).
    pub find_matcher: Option<Matcher>,
}

impl Default for SearchSortUi {
    fn default() -> Self {
        SearchSortUi {
            sort: SortSettings::default(),
            sort_open: false,
            keys: vec![KeyRow::default()],
            sort_error: None,
            dups_open: false,
            batch_open: false,
            batch: vec![BatchRow::default(); 3],
            batch_case: false,
            batch_word: false,
            batch_error: None,
            batch_queue: VecDeque::new(),
            batch_total: 0,
            dup_job: None,
            warn_find: false,
            find_matcher: None,
        }
    }
}

fn cmd(
    id: &'static str,
    name: &'static str,
    m: Menu,
    run: fn(&mut MyEditApp, &Context),
) -> Command<MyEditApp> {
    Command::new(id, name, m, run)
}

fn set_kind(a: &mut MyEditApp, k: FindKind) {
    a.search.kind = k;
    if k != FindKind::Warning {
        a.open_find(false);
    }
}

fn regex_mode(a: &MyEditApp) -> Result<(), &'static str> {
    if a.search.kind == FindKind::Text {
        Ok(())
    } else {
        Err("Solo en el modo de texto o expresión regular")
    }
}

/// Every command of this module.
pub(super) fn register(r: &mut AppRegistry) {
    let b = Menu::Buscar;
    let mode = |c: Command<MyEditApp>| c.menu(12).submenu(MODES);
    r.add(mode(
        cmd(
            "search.mode_text",
            "Buscar texto o expresión regular",
            b,
            |a, _| set_kind(a, FindKind::Text),
        )
        .radio(|a| a.search.kind == FindKind::Text),
    ));
    r.add(mode(
        cmd(
            "search.mode_number_range",
            "Buscar números en un rango (100..250)",
            b,
            |a, _| set_kind(a, FindKind::NumberRange),
        )
        .radio(|a| a.search.kind == FindKind::NumberRange),
    ));
    r.add(mode(
        cmd(
            "search.mode_fuzzy",
            "Búsqueda aproximada (con diferencias)",
            b,
            |a, _| set_kind(a, FindKind::Fuzzy),
        )
        .radio(|a| a.search.kind == FindKind::Fuzzy),
    ));
    r.add(mode(
        cmd(
            "search.mode_warning",
            "Buscar caracteres de aviso",
            b,
            |a, _| set_kind(a, FindKind::Warning),
        )
        .radio(|a| a.search.kind == FindKind::Warning),
    ));
    r.add(mode(
        cmd(
            "search.advanced_regex",
            "Regex avanzada (lookaround y retroreferencias)",
            b,
            |a, _| a.search.advanced = !a.search.advanced,
        )
        .enabled(regex_mode)
        .checked(|a| a.search.advanced)
        .tooltip("Motor con retroceso: (?<=…), (?!…), \\1… Más lento; limitado para no bloquearse"),
    ));
    r.add(mode(
        cmd(
            "search.dot_all",
            "El punto (.) también coincide con los saltos de línea",
            b,
            |a, _| a.search.dot_all = !a.search.dot_all,
        )
        .enabled(regex_mode)
        .checked(|a| a.search.dot_all),
    ));
    r.add(mode(
        cmd(
            "search.overlapping",
            "Coincidencias solapadas",
            b,
            |a, _| a.search.overlapping = !a.search.overlapping,
        )
        .checked(|a| a.search.overlapping)
        .tooltip("Buscar siguiente empieza un carácter después del inicio de la coincidencia seleccionada: «aa» en «aaa» se encuentra dos veces"),
    ));
    let warn = |c: Command<MyEditApp>| c.menu(15).submenu(WARNINGS).scope(Scope::Editor);
    r.add(warn(cmd(
        "search.next_warning",
        "Siguiente carácter de aviso",
        b,
        |a, ctx| a.find_warning(ctx, false),
    )));
    r.add(warn(cmd(
        "search.prev_warning",
        "Carácter de aviso anterior",
        b,
        |a, ctx| a.find_warning(ctx, true),
    )));
    r.add(warn(cmd(
        "search.all_warnings",
        "Buscar todos los caracteres de aviso",
        b,
        |a, _| {
            a.find_all_with(Search {
                kind: FindKind::Warning,
                ..Search::default()
            })
        },
    )));
    r.add(
        cmd(
            "search.batch",
            "Lote de búsquedas y reemplazos…",
            b,
            |a, _| a.ss.batch_open = true,
        )
        .menu(20),
    );
    let c = Menu::Convertir;
    let sort = |c: Command<MyEditApp>| c.menu(30).submenu(SORT_MENU).scope(Scope::Editor);
    r.add(sort(cmd(
        "sort.advanced",
        "Ordenación avanzada (varias claves)…",
        c,
        |a, _| a.ss.sort_open = true,
    )));
    r.add(sort(cmd(
        "sort.duplicates_advanced",
        "Duplicados avanzado…",
        c,
        |a, _| a.ss.dups_open = true,
    )));
    r.add(sort(cmd(
        "sort.bookmark_duplicates",
        "Marcar las líneas duplicadas (opciones de Duplicados avanzado)",
        c,
        |a, ctx| a.bookmark_duplicates(ctx),
    )));
}

impl MyEditApp {
    /// Next / previous warning character in the active tab.
    fn find_warning(&mut self, ctx: &Context, backwards: bool) {
        if self.find_job.is_some() {
            return;
        }
        let m = match SearchQuery::warnings().compile() {
            Ok(m) => m,
            Err(e) => {
                self.set_message(e.spanish());
                return;
            }
        };
        self.find_with(ctx, m, backwards);
        self.ss.warn_find = true;
    }

    /// Bookmarks the duplicate lines of the selected lines (or the whole
    /// document) with the options of "Duplicados avanzado".
    fn bookmark_duplicates(&mut self, ctx: &Context) {
        if self.ss.dup_job.is_some() {
            self.set_message("Ya se están buscando duplicados");
            return;
        }
        let tab = &mut self.tabs[self.active];
        if !matches!(tab.doc.load_state(), LoadState::Ready) {
            self.set_message("El documento aún se está cargando");
            return;
        }
        let sel = tab.ed.selection();
        let range = if sel.is_empty() {
            match tab.ed.narrowed_bytes(&tab.doc) {
                Some(r) if tab.ed.lines.narrow.is_some() => r,
                _ => 0..tab.doc.byte_len(),
            }
        } else {
            match lines_range(&tab.doc, &sel) {
                Ok(r) => r,
                Err(e) => {
                    self.set_message(e.to_string());
                    return;
                }
            }
        };
        let opts = self.ss.sort.dups.clone();
        match DupJob::spawn(ctx, &mut tab.doc, tab.id, range, opts) {
            Ok(j) => {
                self.ss.dup_job = Some(j);
                self.set_message("Buscando líneas duplicadas…");
            }
            Err(e) => self.set_message(e),
        }
    }

    /// Per frame: the batch replace queue and the duplicates job.
    pub(super) fn ss_frame(&mut self, ctx: &Context) {
        if self.replace_job.is_none() {
            if let Some(next) = self.ss.batch_queue.pop_front() {
                let saved = std::mem::replace(&mut self.search, next);
                self.replace_all(ctx);
                self.search = saved;
                if self.ss.batch_queue.is_empty() && self.replace_job.is_none() {
                    self.batch_finished();
                }
                ctx.request_repaint();
            } else if self.ss.batch_total > 0 {
                self.batch_finished();
            }
        }
        if let Some(job) = &self.ss.dup_job {
            match job.rx.try_recv() {
                Ok(res) => {
                    let (tab, version) = (job.tab, job.version);
                    self.ss.dup_job = None;
                    let Some(lines) = res else {
                        self.set_message("Búsqueda de duplicados cancelada");
                        return;
                    };
                    let Some(i) = self.tab_index(tab) else {
                        return;
                    };
                    let t = &mut self.tabs[i];
                    if t.doc.version() != version {
                        self.set_message(
                            "El documento cambió mientras se buscaban duplicados; vuelva a intentarlo",
                        );
                        return;
                    }
                    let n = lines.len();
                    if n > 0 {
                        t.bookmarks.add_many(lines);
                    }
                    self.set_message(format!(
                        "{} líneas duplicadas marcadas",
                        format::num(n as u64)
                    ));
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => self.ss.dup_job = None,
            }
        }
    }

    fn batch_finished(&mut self) {
        let n = std::mem::take(&mut self.ss.batch_total);
        self.set_message(format!(
            "Lote aplicado: {n} búsquedas (cada una se deshace por separado)"
        ));
    }

    /// Starts "Reemplazar todo" for every row of the batch, in order.
    pub(super) fn start_batch_replace(&mut self) -> Result<(), String> {
        if !self.ss.batch_queue.is_empty() || self.replace_job.is_some() {
            return Err("Ya hay un reemplazo en curso".into());
        }
        let list = batch_replaces(&self.ss.batch, self.ss.batch_case, self.ss.batch_word)?;
        if let Some(r) = self.tabs[self.active].lock_reason(false) {
            return Err(r.into());
        }
        self.ss.batch_total = list.len();
        self.ss.batch_queue = list.into();
        Ok(())
    }

    /// The mode menu of the find bar.
    pub(super) fn find_bar_modes(&mut self, ui: &mut Ui) {
        let s = &mut self.search;
        let short = match s.kind {
            FindKind::Text if s.regex && s.advanced => "Regex+",
            FindKind::Text => "Modo",
            FindKind::NumberRange => "Rango",
            FindKind::Fuzzy => "Aprox.",
            FindKind::Warning => "Aviso",
        };
        ui.menu_button(format!("{short} ▾"), |ui| {
            for k in FindKind::ALL {
                ui.radio_value(&mut s.kind, k, k.label());
            }
            ui.separator();
            let text = s.kind == FindKind::Text;
            ui.add_enabled_ui(text && s.regex, |ui| {
                ui.checkbox(&mut s.advanced, "Regex avanzada (lookaround, \\1)")
                    .on_hover_text("Motor con retroceso, limitado para no bloquearse");
                ui.checkbox(&mut s.dot_all, "El punto (.) incluye saltos de línea");
            });
            ui.add_enabled_ui(s.kind == FindKind::Fuzzy, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Diferencias toleradas:");
                    let mut k = s.fuzzy_edits.max(1);
                    ui.add(egui::DragValue::new(&mut k).range(1..=8));
                    s.fuzzy_edits = k;
                });
            });
        })
        .response
        .on_hover_text(
            "Modo de búsqueda: rango numérico, aproximada, caracteres de aviso, regex avanzada",
        );
    }

    /// The windows of this module.
    pub(super) fn ss_windows(&mut self, ctx: &Context) {
        if self.ss.sort_open {
            self.sort_window(ctx);
        }
        if self.ss.dups_open {
            self.dups_window(ctx);
        }
        if self.ss.batch_open {
            self.batch_window(ctx);
        }
    }

    fn sort_window(&mut self, ctx: &Context) {
        let mut open = true;
        let mut run = false;
        egui::Window::new(crate::i18n::tr("Ordenación avanzada"))
            .open(&mut open)
            .resizable(true)
            .default_width(620.0)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(
                        "Ordena las líneas seleccionadas (o todo el documento) por varias claves, en orden. \
                         Los documentos grandes se ordenan en segundo plano con memoria acotada.",
                    )
                    .weak(),
                );
                let ss = &mut self.ss;
                let mut remove = None;
                let n = ss.keys.len();
                egui::Grid::new("sort-keys").striped(true).show(ui, |ui| {
                    for (i, k) in ss.keys.iter_mut().enumerate() {
                        ui.label(format!("{}.", i + 1));
                        egui::ComboBox::from_id_salt(("sort-key", i))
                            .width(200.0)
                            .selected_text(key_label(k.key))
                            .show_ui(ui, |ui| {
                                for (key, l) in SORT_KEYS {
                                    ui.selectable_value(&mut k.key, key, l);
                                }
                            });
                        egui::ComboBox::from_id_salt(("sort-field", i))
                            .selected_text(match k.field {
                                FieldKind::Whole => "Línea entera",
                                FieldKind::Column => "Columna",
                                FieldKind::Word => "Palabra",
                                FieldKind::Chars => "Caracteres",
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut k.field, FieldKind::Whole, "Línea entera");
                                ui.selectable_value(&mut k.field, FieldKind::Column, "Columna");
                                ui.selectable_value(&mut k.field, FieldKind::Word, "Palabra");
                                ui.selectable_value(&mut k.field, FieldKind::Chars, "Caracteres");
                            });
                        ui.horizontal(|ui| match k.field {
                            FieldKind::Whole => {}
                            FieldKind::Column => {
                                ui.label("sep.");
                                ui.add(TextEdit::singleline(&mut k.delimiter).desired_width(28.0))
                                    .on_hover_text("Separador (\\t: tabulador)");
                                ui.label("n.º");
                                ui.add(egui::DragValue::new(&mut k.index).range(1..=10_000));
                            }
                            FieldKind::Word => {
                                ui.label("n.º");
                                ui.add(egui::DragValue::new(&mut k.index).range(1..=10_000));
                            }
                            FieldKind::Chars => {
                                ui.label("desde");
                                ui.add(egui::DragValue::new(&mut k.index).range(1..=1_000_000));
                                ui.label("longitud");
                                ui.add(egui::DragValue::new(&mut k.len).range(0..=1_000_000))
                                    .on_hover_text("0: hasta el final de la línea");
                            }
                        });
                        ui.checkbox(&mut k.descending, "Descendente");
                        ui.checkbox(&mut k.ignore_case, "Sin mayúsculas");
                        if n > 1 && ui.small_button("×").on_hover_text("Quitar la clave").clicked() {
                            remove = Some(i);
                        }
                        ui.end_row();
                    }
                });
                if let Some(i) = remove {
                    ss.keys.remove(i);
                }
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(ss.keys.len() < MAX_SORT_KEYS, egui::Button::new("Añadir clave"))
                        .clicked()
                    {
                        ss.keys.push(KeyRow::default());
                    }
                    run = ui.button("Ordenar").clicked();
                });
                if let Some(e) = &ss.sort_error {
                    ui.colored_label(ui.visuals().error_fg_color, e);
                }
            });
        if !open {
            self.ss.sort_open = false;
        }
        if run {
            self.run_advanced_sort(ctx);
        }
    }

    /// Sorts with the keys of the window ("sort.advanced_repeat").
    pub(super) fn run_advanced_sort(&mut self, ctx: &Context) {
        match spec_of(&self.ss.keys) {
            Ok(spec) => {
                self.ss.sort_error = None;
                self.ss.sort.spec = Some(Arc::new(spec));
                if let Err(e) = self.run_command(ctx, "sort.advanced_repeat") {
                    self.ss.sort_error = Some(e);
                }
            }
            Err(e) => self.ss.sort_error = Some(e),
        }
    }

    fn dups_window(&mut self, ctx: &Context) {
        let mut open = true;
        let mut action = None;
        egui::Window::new(crate::i18n::tr("Duplicados avanzado"))
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(
                        "En las líneas seleccionadas o, sin selección, en todo el documento.",
                    )
                    .weak(),
                );
                let d = &mut self.ss.sort.dups;
                ui.horizontal(|ui| {
                    ui.label("Conservar:");
                    ui.radio_value(&mut d.keep_last, false, "la primera");
                    ui.radio_value(&mut d.keep_last, true, "la última");
                });
                ui.horizontal(|ui| {
                    ui.label("Comparar:");
                    ui.radio_value(&mut d.adjacent, false, "en todo el texto");
                    ui.radio_value(&mut d.adjacent, true, "solo líneas seguidas");
                });
                ui.checkbox(&mut d.ignore_case, "Sin distinguir mayúsculas");
                ui.checkbox(&mut d.trim, "Sin espacios al principio ni al final");
                ui.checkbox(
                    &mut d.all_occurrences,
                    "Marcadores: marcar también la que se conserva",
                );
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Quitar duplicadas").clicked() {
                        action = Some("sort.dedupe_options");
                    }
                    if ui.button("Poner marcadores").clicked() {
                        action = Some("sort.bookmark_duplicates");
                    }
                });
                ui.label(
                    RichText::new("Cadenas divididas (dentro de cada línea seleccionada):").weak(),
                );
                ui.horizontal(|ui| {
                    if ui.button("Ordenar las partes").clicked() {
                        action = Some("sort.split_sort");
                    }
                    if ui.button("Quitar partes repetidas").clicked() {
                        action = Some("sort.split_dedupe");
                    }
                });
            });
        if !open {
            self.ss.dups_open = false;
        }
        if let Some(id) = action {
            if let Err(e) = self.run_command(ctx, id) {
                self.set_message(e);
            }
        }
    }

    fn batch_window(&mut self, ctx: &Context) {
        let mut open = true;
        let mut action = None;
        let running = !self.ss.batch_queue.is_empty() || self.replace_job.is_some();
        egui::Window::new(crate::i18n::tr("Lote de búsquedas y reemplazos"))
            .open(&mut open)
            .resizable(true)
            .default_width(560.0)
            .show(ctx, |ui| {
                let ss = &mut self.ss;
                let mut remove = None;
                let n = ss.batch.len();
                egui::Grid::new("batch-rows").striped(true).show(ui, |ui| {
                    ui.label("");
                    ui.label("Buscar");
                    ui.label("Reemplazar con");
                    ui.label(".*");
                    ui.end_row();
                    for (i, r) in ss.batch.iter_mut().enumerate() {
                        ui.label(format!("{}.", i + 1));
                        ui.add(
                            TextEdit::singleline(&mut r.find)
                                .id_salt(("batch-find", i))
                                .desired_width(200.0),
                        );
                        ui.add(
                            TextEdit::singleline(&mut r.replace)
                                .id_salt(("batch-rep", i))
                                .desired_width(200.0),
                        );
                        ui.checkbox(&mut r.regex, "")
                            .on_hover_text("Expresión regular");
                        if n > 1 && ui.small_button("×").clicked() {
                            remove = Some(i);
                        }
                        ui.end_row();
                    }
                });
                if let Some(i) = remove {
                    ss.batch.remove(i);
                }
                ui.horizontal(|ui| {
                    if ui.button("Añadir fila").clicked() {
                        ss.batch.push(BatchRow::default());
                    }
                    ui.checkbox(&mut ss.batch_case, "Aa")
                        .on_hover_text("Coincidir mayúsculas y minúsculas");
                    ui.checkbox(&mut ss.batch_word, "ab|")
                        .on_hover_text("Solo palabras completas");
                });
                ui.separator();
                ui.horizontal(|ui| {
                    if ui
                        .button("Buscar todas")
                        .on_hover_text("Todas las filas a la vez, en el panel de resultados")
                        .clicked()
                    {
                        action = Some(0);
                    }
                    if ui
                        .add_enabled(!running, egui::Button::new("Reemplazar todo"))
                        .on_hover_text("Fila por fila, en orden, en el documento activo")
                        .clicked()
                    {
                        action = Some(1);
                    }
                    if ui
                        .button("Buscar en archivos…")
                        .on_hover_text("Todas las filas a la vez en «Buscar en archivos»")
                        .clicked()
                    {
                        action = Some(2);
                    }
                    if running {
                        ui.add(egui::Spinner::new());
                    }
                });
                if let Some(e) = &ss.batch_error {
                    ui.colored_label(ui.visuals().error_fg_color, e);
                }
            });
        if !open {
            self.ss.batch_open = false;
        }
        let (case, word) = (self.ss.batch_case, self.ss.batch_word);
        let res = match action {
            Some(0) => batch_search(&self.ss.batch, case, word).map(|s| self.find_all_with(s)),
            Some(1) => self.start_batch_replace(),
            Some(2) => batch_search(&self.ss.batch, case, word).map(|s| {
                let gc = self.grep_context();
                self.grep.open(false, &gc);
                self.grep.query = s.query;
                self.grep.regex = true;
                self.grep.match_case = case;
                self.grep.whole_word = word;
            }),
            _ => return,
        };
        self.ss.batch_error = res.err();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(f: &str, r: &str, regex: bool) -> BatchRow {
        BatchRow {
            find: f.into(),
            replace: r.into(),
            regex,
        }
    }

    #[test]
    fn batch_find_combines_rows() {
        let rows = [
            row("a.b", "", false),
            row("", "", false),
            row(r"\d+", "", true),
        ];
        let s = batch_search(&rows, false, false).unwrap();
        assert_eq!(s.query, r"a\.b|(?:\d+)");
        let d = Document::from_text("x a.b axb 42");
        let m = s.matcher().unwrap();
        assert_eq!(d.find_next(&m, 0), Some(2..5));
        assert_eq!(d.find_next(&m, 5), Some(10..12));
        assert!(batch_search(&[row("", "", false)], false, false).is_err());
        assert!(batch_search(&[row("(", "", true)], false, false).is_err());
    }

    #[test]
    fn batch_replace_applies_rows_in_order() {
        let rows = [row("gato", "perro", false), row("perro", "lobo", false)];
        let list = batch_replaces(&rows, true, false).unwrap();
        let mut d = Document::from_text("gato perro");
        for s in &list {
            d.replace_all(&s.matcher().unwrap(), &s.replacement)
                .unwrap();
        }
        assert_eq!(d.text(0..d.byte_len()), "lobo lobo");
        let e =
            batch_replaces(&[row("ok", "", false), row("(", "", true)], true, false).unwrap_err();
        assert!(e.starts_with("Fila 2"), "{e}");
    }

    #[test]
    fn advanced_sort_spec() {
        let rows = vec![
            KeyRow {
                key: SortKey::Date,
                field: FieldKind::Column,
                delimiter: "\\t".into(),
                index: 2,
                ..KeyRow::default()
            },
            KeyRow {
                key: SortKey::Ipv4,
                descending: true,
                ..KeyRow::default()
            },
        ];
        let s = spec_of(&rows).unwrap();
        assert_eq!(s.key, SortKey::Date);
        assert_eq!(
            s.field,
            Field::Column {
                delimiter: "\t".into(),
                index: 2
            }
        );
        assert_eq!(s.then.len(), 1);
        assert!(s.then[0].descending);
        let bad = vec![
            KeyRow::default(),
            KeyRow {
                key: SortKey::Frequency,
                ..KeyRow::default()
            },
        ];
        assert!(spec_of(&bad)
            .unwrap_err()
            .contains("solo puede ser la primera"));
        assert!(spec_of(&[]).is_err());
    }

    #[test]
    fn warning_description() {
        let d = Document::from_text("a\u{200B}b");
        let w = describe_warning(&d, 1..4);
        assert!(w.starts_with("U+200B"), "{w}");
    }

    #[test]
    fn search_modes_compile() {
        let d = Document::from_text("v1 150 x 99 colour 2.5");
        let s = Search {
            query: "100..200".into(),
            kind: FindKind::NumberRange,
            ..Search::default()
        };
        assert_eq!(d.find_next(&s.matcher().unwrap(), 0), Some(3..6));
        let s = Search {
            query: "color".into(),
            kind: FindKind::Fuzzy,
            fuzzy_edits: 1,
            ..Search::default()
        };
        // Ties prefer the longer match: the whole word "colour".
        assert_eq!(d.find_next(&s.matcher().unwrap(), 0), Some(12..18));
        let s = Search {
            query: r"(?<=x )\d+".into(),
            regex: true,
            advanced: true,
            ..Search::default()
        };
        assert_eq!(d.find_next(&s.matcher().unwrap(), 0), Some(9..11));
        let plain = Search {
            advanced: false,
            ..s
        };
        assert!(
            plain.matcher().is_err(),
            "the default engine has no look-behind"
        );
        assert!(!Search {
            kind: FindKind::NumberRange,
            regex: true,
            ..Search::default()
        }
        .expands());
    }
}
