//! "Datos" side panel: structure of the records of a JSON / JSON Lines
//! document, a CSV / TSV file or a SQL dump, a filter builder synced with a
//! text query (native syntax or SQL), live results, a preview of the
//! selected record and exports. All the work runs in `myedit-json`
//! background jobs over a snapshot of the document.

use crate::i18n::tr;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use eframe::egui::{
    self, Align, Button, Color32, Context, Key, Layout, RichText, ScrollArea, TextEdit, Ui,
};
use myedit_core::{Document, LoadState, Snapshot};
use myedit_json::{
    delimiter_name, detect_format, looks_like_sql, parse_path, parse_query, parse_sql,
    project_record, record_fields, to_sql, AggTable, AnalysisJob, CmpOp, Cond, CsvDialect,
    ExportFormat, ExportJob, Expr, Filter, FilterJob, Format, Func, JType, Lit, Match, Op, Path,
    Plan, Quant, RecordKind, Schema, SchemaNode, Seg, Source, Stage, StrOp, TypeName,
    MAX_SINGLE_RECORD, MAX_STORED_MATCHES, SNIFF_BYTES,
};

use crate::format;

#[cfg(feature = "e2e")]
#[path = "json_e2e.rs"]
mod e2e;

/// What the app must do after the panel ran.
pub enum JsonAction {
    /// Select this byte range in the active editor.
    Select(Range<u64>),
    /// Open this file in a new tab and show the message.
    Open(PathBuf, String),
    Message(String),
}

/// A panel command (see [`records_commands`]); registered in the command
/// registry by `app/feature_commands.rs`.
pub struct RecordsCommand {
    /// Stable identifier.
    pub id: &'static str,
    /// Spanish name shown in the command palette.
    pub name: &'static str,
    /// Suggested shortcut (the registry may choose another one).
    pub shortcut: Option<&'static str>,
    /// Runs the command; the effect is applied the next time the panel is
    /// shown (on the active tab).
    pub run: fn(&mut JsonPanel),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Pending {
    /// CSV mode: show this column (and add `== value` when given).
    Column(String, Option<String>),
    Run,
    Clear,
    ToggleSql,
    Reanalyze,
    ExportCsv,
}

/// Commands of the "Datos" panel (registered by `app/feature_commands.rs`).
pub fn records_commands() -> Vec<RecordsCommand> {
    vec![
        RecordsCommand {
            id: "datos.panel",
            name: "Datos: mostrar u ocultar el panel (JSON, CSV, SQL)",
            // Ctrl+Shift+D is "Duplicar línea" (docs/keymap.md).
            shortcut: Some("Ctrl+Alt+D"),
            run: |p| p.open = !p.open,
        },
        RecordsCommand {
            id: "datos.filtrar",
            name: "Datos: ejecutar la consulta",
            shortcut: None,
            run: |p| p.push(Pending::Run),
        },
        RecordsCommand {
            id: "datos.limpiar",
            name: "Datos: limpiar el filtro y los resultados",
            shortcut: None,
            run: |p| p.push(Pending::Clear),
        },
        RecordsCommand {
            id: "datos.sintaxis",
            name: "Datos: alternar la sintaxis de la consulta (filtro / SQL)",
            shortcut: None,
            run: |p| p.push(Pending::ToggleSql),
        },
        RecordsCommand {
            id: "datos.reanalizar",
            name: "Datos: reanalizar el documento",
            shortcut: None,
            run: |p| p.push(Pending::Reanalyze),
        },
        RecordsCommand {
            id: "datos.exportar_csv",
            name: "Datos: exportar los resultados a CSV",
            shortcut: None,
            run: |p| p.push(Pending::ExportCsv),
        },
    ]
}

/// Re-sniff an edited untitled document at most this often (seconds).
const RECHECK_EVERY: f64 = 1.0;
/// Bytes of a record shown in the preview pane.
const PREVIEW_READ: u64 = 4 << 20;
const PREVIEW_OUT: usize = 256 << 10;
const TOP_VALUES: usize = 20;

#[derive(Clone, Copy, PartialEq, Eq)]
enum BOp {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
    Contains,
    IContains,
    StartsWith,
    EndsWith,
    Regex,
    Exists,
    Missing,
    Is,
}

impl BOp {
    const ALL: [BOp; 14] = [
        BOp::Eq,
        BOp::Ne,
        BOp::Gt,
        BOp::Ge,
        BOp::Lt,
        BOp::Le,
        BOp::Contains,
        BOp::IContains,
        BOp::StartsWith,
        BOp::EndsWith,
        BOp::Regex,
        BOp::Exists,
        BOp::Missing,
        BOp::Is,
    ];

    fn label(self) -> &'static str {
        match self {
            BOp::Eq => "= igual a",
            BOp::Ne => "≠ distinto de",
            BOp::Gt => "> mayor que",
            BOp::Ge => "≥ mayor o igual",
            BOp::Lt => "< menor que",
            BOp::Le => "≤ menor o igual",
            BOp::Contains => "contiene",
            BOp::IContains => "contiene (sin mayúsc.)",
            BOp::StartsWith => "empieza por",
            BOp::EndsWith => "termina en",
            BOp::Regex => "expresión regular",
            BOp::Exists => "existe",
            BOp::Missing => "no existe",
            BOp::Is => "es de tipo",
        }
    }

    fn needs_value(self) -> bool {
        !matches!(self, BOp::Exists | BOp::Missing)
    }
}

#[derive(Clone, PartialEq)]
struct Row {
    path: String,
    op: BOp,
    value: String,
}

/// The value typed in a builder row, as text that parses back to `l`.
fn lit_input(l: &Lit) -> String {
    match l {
        Lit::Str(s) if Lit::from_input(s) == *l => s.clone(),
        other => other.to_string(),
    }
}

impl Row {
    fn to_cond(&self) -> Result<Cond, String> {
        let path =
            parse_path(&self.path).map_err(|e| format!("Campo «{}»: {}", self.path, e.message))?;
        let v = self.value.clone();
        let op = match self.op {
            BOp::Eq => Op::Cmp(CmpOp::Eq, Lit::from_input(&v)),
            BOp::Ne => Op::Cmp(CmpOp::Ne, Lit::from_input(&v)),
            BOp::Gt => Op::Cmp(CmpOp::Gt, Lit::from_input(&v)),
            BOp::Ge => Op::Cmp(CmpOp::Ge, Lit::from_input(&v)),
            BOp::Lt => Op::Cmp(CmpOp::Lt, Lit::from_input(&v)),
            BOp::Le => Op::Cmp(CmpOp::Le, Lit::from_input(&v)),
            BOp::Contains => Op::Str {
                op: StrOp::Contains,
                text: v,
                ci: false,
            },
            BOp::IContains => Op::Str {
                op: StrOp::Contains,
                text: v,
                ci: true,
            },
            BOp::StartsWith => Op::Str {
                op: StrOp::StartsWith,
                text: v,
                ci: false,
            },
            BOp::EndsWith => Op::Str {
                op: StrOp::EndsWith,
                text: v,
                ci: false,
            },
            BOp::Regex => Op::Regex {
                pattern: v,
                ci: false,
            },
            BOp::Exists => Op::Exists,
            BOp::Missing => Op::Missing,
            BOp::Is => Op::Is(
                TypeName::ALL
                    .iter()
                    .copied()
                    .find(|t| t.word() == v)
                    .unwrap_or(TypeName::String),
            ),
        };
        Ok(Cond::new(path, op))
    }

    fn from_cond(c: &Cond) -> Option<Row> {
        if c.quant != Quant::Any || c.func != Func::Value {
            return None;
        }
        let path = c.path.to_string();
        let (op, value) = match &c.op {
            Op::Cmp(o, l) => (
                match o {
                    CmpOp::Eq => BOp::Eq,
                    CmpOp::Ne => BOp::Ne,
                    CmpOp::Gt => BOp::Gt,
                    CmpOp::Ge => BOp::Ge,
                    CmpOp::Lt => BOp::Lt,
                    CmpOp::Le => BOp::Le,
                },
                lit_input(l),
            ),
            Op::Str {
                op: StrOp::Contains,
                text,
                ci,
            } => (
                if *ci { BOp::IContains } else { BOp::Contains },
                text.clone(),
            ),
            Op::Str {
                op: StrOp::StartsWith,
                text,
                ci: false,
            } => (BOp::StartsWith, text.clone()),
            Op::Str {
                op: StrOp::EndsWith,
                text,
                ci: false,
            } => (BOp::EndsWith, text.clone()),
            Op::Regex { pattern, ci: false } => (BOp::Regex, pattern.clone()),
            Op::Exists => (BOp::Exists, String::new()),
            Op::Missing => (BOp::Missing, String::new()),
            Op::Is(t) => (BOp::Is, t.word().to_string()),
            _ => return None,
        };
        // Only if it round-trips (e.g. a number typed as text would not).
        let row = Row { path, op, value };
        (row.to_cond().ok().as_ref() == Some(c)).then_some(row)
    }
}

/// Builder rows combined with AND or OR.
#[derive(Clone, Default)]
struct Builder {
    any: bool,
    rows: Vec<Row>,
}

impl Builder {
    fn to_expr(&self) -> Result<Option<Expr>, String> {
        let mut v = Vec::new();
        for r in &self.rows {
            if r.path.trim().is_empty() {
                continue;
            }
            v.push(Expr::Cond(r.to_cond()?));
        }
        Ok(match v.len() {
            0 => None,
            1 => v.pop(),
            _ if self.any => Some(Expr::Or(v)),
            _ => Some(Expr::And(v)),
        })
    }

    fn from_expr(e: &Expr) -> Option<Builder> {
        let conds = |v: &[Expr]| -> Option<Vec<Row>> {
            v.iter()
                .map(|e| match e {
                    Expr::Cond(c) => Row::from_cond(c),
                    _ => None,
                })
                .collect()
        };
        match e {
            Expr::Cond(c) => Some(Builder {
                any: false,
                rows: vec![Row::from_cond(c)?],
            }),
            Expr::And(v) => Some(Builder {
                any: false,
                rows: conds(v)?,
            }),
            Expr::Or(v) => Some(Builder {
                any: true,
                rows: conds(v)?,
            }),
            Expr::Not(_) => None,
        }
    }
}

struct FilterRun {
    job: FilterJob,
    matches: Vec<Match>,
    dropped: bool,
    plan: Arc<Plan>,
    layout: Arc<myedit_json::Layout>,
}

struct Export {
    job: ExportJob,
    format: ExportFormat,
}

/// What the preview pane shows for the selected record.
enum Preview {
    /// Pretty-printed JSON (or raw text), possibly cut.
    Text(String, bool),
    /// field: value rows (name, text, is null).
    Fields(Vec<(String, String, bool)>),
}

/// Analysis of one snapshot of a document.
struct Analysis {
    snap: Arc<Snapshot>,
    version: u64,
    format: Format,
    job: AnalysisJob,
    schema: Option<Arc<Schema>>,
    generation: u64,
    paths: Vec<String>,
    expanded: HashSet<String>,
    field: Option<Path>,
    builder: Builder,
    builder_synced: bool,
    query: String,
    query_error: Option<String>,
    /// The query is written in SQL.
    sql_mode: bool,
    run: Option<FilterRun>,
    export: Option<Export>,
    selected: Option<usize>,
    preview: Option<(usize, Preview)>,
    /// JSON preview as a field table instead of pretty JSON.
    preview_table: bool,
    /// SQL dump table to select once the layout is known (by name).
    want_table: Option<String>,
    /// Field names of the tree as drawn this frame, with their rects.
    #[cfg(feature = "e2e")]
    drawn: Vec<(String, egui::Rect)>,
}

struct TabJson {
    key: (Option<PathBuf>, u64),
    checked_at: f64,
    /// What detection found.
    detected: Option<Format>,
    /// CSV dialect chosen by the user in the panel.
    csv_override: Option<CsvDialect>,
    analysis: Option<Analysis>,
}

impl TabJson {
    fn format(&self) -> Option<Format> {
        match (self.detected, self.csv_override) {
            (Some(Format::Csv(_)), Some(d)) => Some(Format::Csv(d)),
            (f, _) => f,
        }
    }
}

/// State of the "Datos" panel for every tab.
#[derive(Default)]
pub struct JsonPanel {
    pub open: bool,
    tabs: HashMap<u64, TabJson>,
    pending: Vec<Pending>,
    #[cfg(feature = "e2e")]
    e2e: e2e::State,
}

fn type_color(t: JType, dark: bool) -> Color32 {
    let (l, d) = match t {
        JType::String => ((30, 130, 60), (110, 200, 120)),
        JType::Int | JType::Float => ((30, 90, 190), (110, 160, 255)),
        JType::Bool => ((190, 110, 0), (240, 170, 70)),
        JType::Null => ((120, 120, 120), (150, 150, 150)),
        JType::Object => ((130, 60, 170), (190, 140, 240)),
        JType::Array => ((0, 130, 140), (90, 200, 210)),
        JType::Date | JType::DateTime => ((170, 60, 90), (240, 130, 160)),
    };
    let (r, g, b) = if dark { d } else { l };
    Color32::from_rgb(r, g, b)
}

/// Type label; in CSV / SQL a null is an empty cell.
fn type_label(t: JType, tabular: bool) -> &'static str {
    if tabular && t == JType::Null {
        "vacío"
    } else {
        t.label()
    }
}

fn badge(ui: &mut Ui, t: JType, text: String) {
    let c = type_color(t, ui.visuals().dark_mode);
    ui.label(
        RichText::new(text)
            .small()
            .color(c)
            .background_color(c.gamma_multiply(0.14)),
    );
}

fn pct(x: f64) -> String {
    if x >= 0.9995 {
        "100 %".into()
    } else if x < 0.001 && x > 0.0 {
        "<0,1 %".into()
    } else {
        format!("{:.1} %", x * 100.0).replace('.', ",")
    }
}

fn number(x: f64) -> String {
    if x.fract() == 0.0 && x.abs() < 1e15 {
        let s = format::num(x.abs() as u64);
        if x < 0.0 {
            format!("-{s}")
        } else {
            s
        }
    } else {
        format!("{x}").replace('.', ",")
    }
}

fn export_path(doc: &Document, ext: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("MyEdit");
    let _ = std::fs::create_dir_all(&dir);
    let stem = doc
        .path()
        .and_then(|p| p.file_stem())
        .map_or_else(|| "datos".to_string(), |s| s.to_string_lossy().into_owned());
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut n = 0;
    loop {
        let p = dir.join(format!(
            "{stem}-filtrado-{t}{}.{ext}",
            if n == 0 {
                String::new()
            } else {
                format!("-{n}")
            }
        ));
        if !p.exists() {
            return p;
        }
        n += 1;
    }
}

/// Default operator for a field, from its dominant type.
fn default_op(node: Option<&SchemaNode>) -> BOp {
    let types = node.map(|n| n.stats.types_seen()).unwrap_or_default();
    match types.iter().map(|t| t.0).find(|t| *t != JType::Null) {
        Some(JType::Int | JType::Float | JType::Date | JType::DateTime) => BOp::Ge,
        Some(JType::Object | JType::Array) | None => BOp::Exists,
        _ => BOp::Eq,
    }
}

/// One line of text for a results row.
fn one_line(bytes: &[u8], max: usize) -> String {
    let s = String::from_utf8_lossy(bytes);
    let mut out: String = s
        .chars()
        .take(max)
        .map(|c| match c {
            '\n' => '⏎',
            '\t' => '→',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    if s.chars().count() > max {
        out.push('…');
    }
    out
}

impl Analysis {
    fn start(ctx: &Context, doc: &mut Document, format: impl Into<Format>) -> Analysis {
        let format = format.into();
        let snap = Arc::new(doc.snapshot());
        let c = ctx.clone();
        let job = AnalysisJob::spawn(snap.clone(), format, None, move || c.request_repaint());
        Analysis {
            snap,
            version: doc.version(),
            format,
            job,
            schema: None,
            generation: 0,
            paths: Vec::new(),
            expanded: HashSet::new(),
            field: None,
            builder: Builder::default(),
            builder_synced: true,
            query: String::new(),
            query_error: None,
            sql_mode: format.is_tabular() && matches!(format, Format::Sql(_)),
            run: None,
            export: None,
            selected: None,
            preview: None,
            preview_table: false,
            want_table: None,
            #[cfg(feature = "e2e")]
            drawn: Vec::new(),
        }
    }

    fn tabular(&self) -> bool {
        self.format.is_tabular()
    }

    /// Carries the user's filter over to a fresh analysis.
    fn restart(&mut self, ctx: &Context, doc: &mut Document, format: Format) {
        let table = self
            .job
            .layout()
            .and_then(|l| l.sql().map(|(s, t)| s.tables[t].name.clone()));
        let mut a = Analysis::start(ctx, doc, format);
        a.builder = std::mem::take(&mut self.builder);
        a.builder_synced = self.builder_synced;
        a.query = std::mem::take(&mut self.query);
        a.sql_mode = self.sql_mode;
        a.want_table = table.or(self.want_table.take());
        if format == self.format {
            a.expanded = std::mem::take(&mut self.expanded);
            a.field = self.field.take();
        }
        *self = a;
    }

    /// Switches a SQL dump to another table (the layout is reused).
    fn select_table(&mut self, ctx: &Context, table: usize) {
        let Some(layout) = self.job.layout() else {
            return;
        };
        if layout.sql().is_none_or(|(_, t)| t == table) {
            return;
        }
        let Some(l) = layout.with_table(table) else {
            return;
        };
        let c = ctx.clone();
        self.job =
            AnalysisJob::spawn_layout(self.snap.clone(), Arc::new(l), move || c.request_repaint());
        self.schema = None;
        self.generation = 0;
        self.paths.clear();
        self.expanded.clear();
        self.field = None;
        self.run = None;
        self.selected = None;
        self.preview = None;
    }

    fn poll(&mut self, ctx: &Context) {
        if let Some(name) = self.want_table.clone() {
            if let Some(l) = self.job.layout() {
                self.want_table = None;
                if let Some(i) = l.sql().and_then(|(s, _)| s.table(&name)) {
                    self.select_table(ctx, i);
                }
            }
        }
        let g = self.job.generation();
        if g != self.generation {
            self.generation = g;
            self.schema = self.job.schema();
            if let Some(s) = &self.schema {
                self.paths = s.paths().iter().map(|(p, _)| p.to_string()).collect();
                if self.expanded.is_empty() {
                    // Open the first level of objects by default.
                    for (p, n) in s.paths() {
                        if p.0.len() == 1
                            && (n.fields.len() + n.items.iter().count()) > 0
                            && self.expanded.len() < 8
                        {
                            self.expanded.insert(p.to_string());
                        }
                    }
                }
            }
        }
        if let Some(r) = &mut self.run {
            let new = r.job.poll_matches();
            let room = MAX_STORED_MATCHES.saturating_sub(r.matches.len());
            r.matches.extend(new.into_iter().take(room));
            // The job stops delivering at the cap and keeps counting.
            r.dropped =
                r.job.matched() > r.matches.len() as u64 && r.matches.len() >= MAX_STORED_MATCHES;
        }
    }

    /// The builder's expression in the current syntax.
    fn sync_query_from_builder(&mut self) {
        match self.builder.to_expr() {
            Ok(Some(e)) => {
                self.query = match (self.sql_mode, to_sql(&e)) {
                    (true, Some(s)) => s,
                    (true, None) => {
                        self.sql_mode = false;
                        e.to_string()
                    }
                    (false, _) => e.to_string(),
                };
                self.query_error = None;
            }
            Ok(None) => {
                self.query.clear();
                self.query_error = None;
            }
            Err(e) => self.query_error = Some(e),
        }
        self.builder_synced = true;
    }

    /// The WHERE part of the query text, when the builder can show it.
    fn query_expr(&self) -> Result<Option<Expr>, String> {
        if self.sql_mode {
            let q = parse_sql(&self.query).map_err(|e| e.to_string())?;
            if q.is_where_only() {
                Ok(q.where_)
            } else {
                Ok(None)
            }
        } else {
            parse_query(&self.query)
                .map(Some)
                .map_err(|e| e.to_string())
        }
    }

    fn sync_builder_from_query(&mut self) {
        if self.query.trim().is_empty() {
            self.builder = Builder::default();
            self.builder_synced = true;
            self.query_error = None;
            return;
        }
        // Auto-detect the syntax while typing.
        let t = self.query.trim_start();
        if !self.sql_mode && looks_like_sql(&self.query) {
            self.sql_mode = true;
        } else if self.sql_mode && (t.starts_with('.') || parse_query(&self.query).is_ok()) {
            self.sql_mode = false;
        }
        match self.query_expr() {
            Ok(Some(e)) => {
                self.query_error = None;
                match Builder::from_expr(&e) {
                    Some(b) => {
                        self.builder = b;
                        self.builder_synced = true;
                    }
                    None => self.builder_synced = false,
                }
            }
            Ok(None) => {
                self.query_error = None;
                self.builder_synced = false;
            }
            Err(e) => self.query_error = Some(e),
        }
    }

    /// Switches the query syntax, translating the text when possible.
    fn set_sql_mode(&mut self, sql: bool) {
        if sql == self.sql_mode {
            return;
        }
        let expr = self.query_expr();
        self.sql_mode = sql;
        if self.query.trim().is_empty() {
            return;
        }
        if let Ok(Some(e)) = expr {
            if sql {
                match to_sql(&e) {
                    Some(s) => self.query = s,
                    None => {
                        self.sql_mode = false;
                        self.query_error = Some(
                            "Esta consulta usa funciones sin equivalente en SQL (all(), ~*…)"
                                .into(),
                        );
                        return;
                    }
                }
            } else {
                self.query = e.to_string();
            }
            self.query_error = None;
        }
    }

    /// Whether the filter already has a condition on `path`.
    fn has_field(&self, path: &Path) -> bool {
        let p = path.to_string();
        self.builder_synced && self.builder.rows.iter().any(|r| r.path.trim() == p)
    }

    /// One click on a field of the tree: shows its details and adds a
    /// condition on it to the filter, once (a field already in the filter
    /// is not added again).
    fn click_field(&mut self, path: &Path, op: BOp) {
        if !self.has_field(path) {
            self.add_row(path, op, String::new());
        }
        self.field = Some(path.clone());
    }

    fn add_row(&mut self, path: &Path, op: BOp, value: String) {
        if !self.builder_synced {
            self.builder = Builder::default();
        }
        self.builder.rows.retain(|r| !r.path.trim().is_empty());
        self.builder.rows.push(Row {
            path: path.to_string(),
            op,
            value,
        });
        self.sync_query_from_builder();
    }

    /// The query as a plan (native syntax: just a filter).
    fn compile(&self) -> Result<Plan, String> {
        if self.sql_mode {
            parse_sql(&self.query)
                .and_then(|q| q.plan())
                .map_err(|e| e.to_string())
        } else {
            Filter::parse(&self.query)
                .map(|f| Plan::filter(Arc::new(f)))
                .map_err(|e| e.to_string())
        }
    }

    fn run_filter(&mut self, ctx: &Context) {
        let Some(layout) = self.job.layout() else {
            return;
        };
        let plan = match self.compile() {
            Ok(p) => p,
            Err(e) => {
                self.query_error = Some(e);
                return;
            }
        };
        // FROM picks the table of a SQL dump (JSON / CSV ignore it).
        if let (Some(t), Some((sql, sel))) = (&plan.table, layout.sql()) {
            match sql.table(t) {
                Some(i) if i != sel => self.select_table(ctx, i),
                Some(_) => {}
                None => {
                    self.query_error = Some(format!(
                        "La tabla «{t}» no está en el volcado (tablas: {})",
                        sql.tables
                            .iter()
                            .map(|t| t.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                    return;
                }
            }
        }
        self.query_error = None;
        let plan = Arc::new(plan);
        let c = ctx.clone();
        let job =
            FilterJob::spawn_plan(self.snap.clone(), layout.clone(), plan.clone(), move || {
                c.request_repaint()
            });
        self.run = Some(FilterRun {
            job,
            matches: Vec::new(),
            dropped: false,
            plan,
            layout,
        });
        self.selected = None;
        self.preview = None;
    }

    fn clear(&mut self) {
        self.query.clear();
        self.builder = Builder::default();
        self.builder_synced = true;
        self.query_error = None;
        self.run = None;
        self.selected = None;
        self.preview = None;
    }

    /// Exports the results; an aggregate table is written right away.
    fn start_export(
        &mut self,
        ctx: &Context,
        doc: &Document,
        format: ExportFormat,
    ) -> Option<JsonAction> {
        let run = self.run.as_ref()?;
        if let Some(t) = run.job.table() {
            let path = export_path(doc, format.extension());
            return Some(match write_table(&t, format, &path) {
                Ok(()) => JsonAction::Open(
                    path,
                    format!(
                        "Exportadas {} filas como {}",
                        format::num(t.rows.len() as u64),
                        format.label()
                    ),
                ),
                Err(e) => JsonAction::Message(format!("No se pudo exportar: {e}")),
            });
        }
        let plan = &run.plan;
        // Ordered or limited results are exported as listed; otherwise the
        // filter streams over the file again.
        let listed = (!plan.is_streaming() || plan.limit.is_some() || plan.offset > 0)
            .then(|| Arc::new(run.matches.clone()));
        let c = ctx.clone();
        let job = ExportJob::spawn_plan(
            self.snap.clone(),
            run.layout.clone(),
            plan.clone(),
            listed,
            format,
            export_path(doc, format.extension()),
            move || c.request_repaint(),
        );
        self.export = Some(Export { job, format });
        None
    }

    /// Export formats offered for the current source and query.
    fn export_formats(&self) -> Vec<(ExportFormat, &'static str)> {
        let projected = self
            .run
            .as_ref()
            .is_some_and(|r| !r.plan.columns.is_empty());
        let table = self
            .run
            .as_ref()
            .is_some_and(|r| r.plan.aggregate.is_some());
        if table {
            return vec![
                (ExportFormat::Csv, "Como CSV (nueva pestaña)"),
                (ExportFormat::Tsv, "Como TSV (nueva pestaña)"),
                (ExportFormat::JsonLines, "Como JSON Lines (nueva pestaña)"),
            ];
        }
        match self.format {
            Format::Json(_) => {
                let mut v = vec![
                    (ExportFormat::JsonArray, "Como array JSON (nueva pestaña)"),
                    (ExportFormat::JsonLines, "Como JSON Lines (nueva pestaña)"),
                ];
                if projected {
                    v.push((ExportFormat::Csv, "Columnas del SELECT como CSV"));
                    v.push((
                        ExportFormat::SqlInsert,
                        "Columnas del SELECT como INSERT SQL",
                    ));
                }
                v
            }
            Format::Csv(_) => vec![
                (ExportFormat::Csv, "Como CSV (nueva pestaña)"),
                (ExportFormat::Tsv, "Como TSV (nueva pestaña)"),
                (ExportFormat::JsonLines, "Como JSON Lines (nueva pestaña)"),
                (ExportFormat::SqlInsert, "Como INSERT SQL (nueva pestaña)"),
            ],
            Format::Sql(_) => vec![
                (ExportFormat::Csv, "Como CSV (nueva pestaña)"),
                (ExportFormat::SqlInsert, "Como INSERT SQL (nueva pestaña)"),
                (ExportFormat::JsonLines, "Como JSON Lines (nueva pestaña)"),
            ],
        }
    }
}

/// Writes an aggregate table.
fn write_table(t: &AggTable, format: ExportFormat, path: &std::path::Path) -> std::io::Result<()> {
    let mut w = std::io::BufWriter::new(std::fs::File::create(path)?);
    let field = |s: &str, d: char| -> String {
        if s.contains([d, '"', '\n', '\r']) {
            format!("\"{}\"", s.replace('"', "\"\""))
        } else {
            s.to_string()
        }
    };
    match format {
        ExportFormat::Csv | ExportFormat::Tsv => {
            let d = if format == ExportFormat::Csv {
                ','
            } else {
                '\t'
            };
            for row in std::iter::once(&t.headers).chain(&t.rows) {
                let line: Vec<String> = row.iter().map(|s| field(s, d)).collect();
                writeln!(w, "{}", line.join(&d.to_string()))?;
            }
        }
        _ => {
            for row in &t.rows {
                let mut m = serde_json::Map::new();
                for (h, v) in t.headers.iter().zip(row) {
                    let val = match serde_json::from_str::<serde_json::Value>(v) {
                        Ok(x @ (serde_json::Value::Number(_) | serde_json::Value::Bool(_))) => x,
                        _ if v == "null" => serde_json::Value::Null,
                        _ => serde_json::Value::String(v.clone()),
                    };
                    m.insert(h.clone(), val);
                }
                writeln!(w, "{}", serde_json::Value::Object(m))?;
            }
        }
    }
    w.flush()
}

impl JsonPanel {
    #[allow(dead_code)]
    fn push(&mut self, p: Pending) {
        self.open = true;
        self.pending.push(p);
    }

    /// Stops every running filter (the panel was closed): their results
    /// would only pile up unseen. Finished results are kept.
    fn cancel_filters(&mut self) {
        for t in self.tabs.values_mut() {
            if let Some(r) = t.analysis.as_mut().and_then(|a| a.run.as_mut()) {
                if !r.job.is_finished() {
                    r.job.cancel();
                }
            }
        }
    }

    /// CSV mode (app/csv_ui.rs): reads tab `tab` with dialect `d` and
    /// shows column `name` (adding a `== value` condition when given).
    /// `open` also opens the panel; otherwise only an open panel follows.
    pub fn csv_column(
        &mut self,
        tab: u64,
        d: CsvDialect,
        name: String,
        value: Option<String>,
        open: bool,
    ) {
        if !open && !self.open {
            return;
        }
        if let Some(t) = self.tabs.get_mut(&tab) {
            if matches!(t.detected, Some(Format::Csv(_))) || t.detected.is_none() {
                t.detected = Some(Format::Csv(d));
                t.csv_override = Some(d);
            }
        }
        self.open = true;
        self.pending.retain(|p| !matches!(p, Pending::Column(..)));
        self.pending.push(Pending::Column(name, value));
    }

    /// e2e: where field `name` of the tree of tab `tab` was drawn.
    #[cfg(feature = "e2e")]
    pub fn e2e_field_rect(&self, tab: u64, name: &str) -> Option<egui::Rect> {
        let an = self.tabs.get(&tab)?.analysis.as_ref()?;
        an.drawn.iter().find(|(n, _)| n == name).map(|(_, r)| *r)
    }

    /// e2e: the fields of the filter conditions of tab `tab`.
    #[cfg(feature = "e2e")]
    pub fn e2e_filter_fields(&self, tab: u64) -> Vec<String> {
        self.tabs
            .get(&tab)
            .and_then(|t| t.analysis.as_ref())
            .map(|an| an.builder.rows.iter().map(|r| r.path.clone()).collect())
            .unwrap_or_default()
    }

    /// The record format of the active tab (drives the menu item and hint).
    pub fn detected(&self, tab: u64) -> Option<Format> {
        self.tabs.get(&tab).and_then(|t| t.format())
    }

    /// Status bar hint; clicking it opens the panel.
    pub fn status_hint(&mut self, ui: &mut Ui, tab: u64) {
        let Some(f) = self.detected(tab) else {
            return;
        };
        if self.open {
            return;
        }
        let text = match f {
            Format::Json(myedit_json::Mode::Lines) => "JSON Lines detectado — Datos".to_string(),
            Format::Json(_) => "JSON detectado — Datos".to_string(),
            Format::Sql(_) => "Volcado SQL detectado — Datos".to_string(),
            f => format!("{} detectado — Datos", f.name()),
        };
        if ui
            .link(text)
            .on_hover_text(
                "Abre el panel de datos: estructura de los registros, filtros por campo y consultas SQL",
            )
            .clicked()
        {
            self.open = true;
        }
        ui.separator();
    }

    fn detect_tab(&mut self, tab: u64, doc: &Document, now: f64) {
        let key = (doc.path().map(|p| p.to_path_buf()), doc.version());
        let ready = matches!(
            doc.load_state(),
            LoadState::Ready | LoadState::Indexing { .. }
        );
        let t = self.tabs.entry(tab).or_insert(TabJson {
            key: (None, u64::MAX),
            checked_at: f64::NEG_INFINITY,
            detected: None,
            csv_override: None,
            analysis: None,
        });
        if !ready || t.key == key {
            return;
        }
        let path_changed = t.key.0 != key.0;
        if !path_changed && now - t.checked_at < RECHECK_EVERY {
            return;
        }
        if path_changed {
            t.analysis = None;
            t.csv_override = None;
        }
        t.key = key;
        t.checked_at = now;
        let len = doc.byte_len();
        let head = doc.bytes(0..len.min(SNIFF_BYTES));
        let f = detect_format(doc.path(), &head, len);
        // Keep the kind (and the user's CSV choices) while it stays the same.
        if std::mem::discriminant(&f) != std::mem::discriminant(&t.detected)
            || f.map(|x| x.name()) != t.detected.map(|x| x.name())
        {
            t.csv_override = None;
        }
        t.detected = f;
        if t.detected.is_none() {
            t.analysis = None;
        }
    }

    fn apply_pending(&mut self, ctx: &Context, tab: u64, doc: &mut Document) -> Option<JsonAction> {
        let pending = std::mem::take(&mut self.pending);
        let mut action = None;
        let t = self.tabs.get_mut(&tab)?;
        let format = t.format();
        let an = t.analysis.as_mut()?;
        for p in pending {
            match p {
                Pending::Run => {
                    if an.job.layout().is_some() && !an.query.trim().is_empty() {
                        an.run_filter(ctx);
                    }
                }
                Pending::Column(name, value) => {
                    let path = Path(vec![Seg::Key(name)]);
                    if let Some(v) = value {
                        an.add_row(&path, BOp::Eq, v);
                    }
                    an.field = Some(path);
                }
                Pending::Clear => an.clear(),
                Pending::ToggleSql => an.set_sql_mode(!an.sql_mode),
                Pending::Reanalyze => {
                    if let Some(f) = format {
                        an.restart(ctx, doc, f);
                    }
                }
                Pending::ExportCsv => {
                    let ok = an
                        .run
                        .as_ref()
                        .is_some_and(|r| r.job.is_finished() && r.job.matched() > 0);
                    if ok && an.export.is_none() {
                        let f = if an.export_formats().iter().any(|x| x.0 == ExportFormat::Csv) {
                            ExportFormat::Csv
                        } else {
                            ExportFormat::JsonLines
                        };
                        action = an.start_export(ctx, doc, f);
                    } else {
                        action = Some(JsonAction::Message(
                            "No hay resultados terminados que exportar".into(),
                        ));
                    }
                }
            }
        }
        action
    }

    /// Shows the panel for the active tab (call before the central panel).
    pub fn show(
        &mut self,
        ui: &mut Ui,
        tab: u64,
        doc: &mut Document,
        live_tabs: &[u64],
    ) -> Option<JsonAction> {
        let ctx = ui.ctx().clone();
        let now = ctx.input(|i| i.time);
        self.tabs.retain(|id, _| live_tabs.contains(id));
        self.detect_tab(tab, doc, now);
        #[cfg(feature = "e2e")]
        let e2e_action = self.e2e_step(&ctx, tab, doc);
        #[cfg(not(feature = "e2e"))]
        let e2e_action = None;
        if !self.open {
            // Closed from the menu or by a closed tab's panel: stop filters.
            self.cancel_filters();
            return e2e_action;
        }
        let t = self.tabs.get_mut(&tab)?;
        let format = t.format()?;
        if t.analysis.as_ref().is_none_or(|a| a.format != format) {
            match t.analysis.as_mut() {
                // Same kind with other options (CSV dialect): keep the query.
                Some(a)
                    if a.format.name() == format.name()
                        || a.format.is_tabular() && format.is_tabular() =>
                {
                    a.restart(&ctx, doc, format)
                }
                _ => t.analysis = Some(Analysis::start(&ctx, doc, format)),
            }
        }
        let pending_action = self.apply_pending(&ctx, tab, doc);
        let t = self.tabs.get_mut(&tab)?;
        let an = t.analysis.as_mut().unwrap();
        an.poll(&ctx);
        let mut action = None;
        let mut close = false;
        let mut new_csv = None;
        egui::Panel::right("json-panel")
            .resizable(true)
            .default_size(460.0)
            .size_range(320.0..=1000.0)
            .show(ui, |ui| {
                let h = header(ui, &ctx, an, doc);
                close = h.0;
                new_csv = h.1;
                let h = ui.available_height();
                egui::Panel::top("json-structure")
                    .resizable(true)
                    .default_size(h * 0.45)
                    .size_range((h * 0.25).max(120.0)..=(h * 0.75).max(130.0))
                    .show(ui, |ui| {
                        structure(ui, an);
                    });
                if an.selected.is_some() {
                    egui::Panel::bottom("json-preview")
                        .resizable(true)
                        .default_size(h * 0.28)
                        .size_range((h * 0.15).max(80.0)..=(h * 0.6).max(90.0))
                        .show(ui, |ui| {
                            preview_pane(ui, an);
                        });
                }
                egui::CentralPanel::no_frame().show(ui, |ui| {
                    action = filter_ui(ui, &ctx, an, doc);
                });
            });
        if let Some(d) = new_csv {
            t.csv_override = Some(d);
        }
        if close {
            self.open = false;
        }
        let an = self.tabs.get(&tab)?.analysis.as_ref()?;
        if let Some(r) = &an.run {
            if !r.job.is_finished() {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
            }
        }
        if !an.job.is_finished() || an.export.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
        action.or(pending_action).or(e2e_action)
    }
}

/// Title, progress, format options and the stale-analysis warning.
/// Returns (close, new CSV dialect).
fn header(
    ui: &mut Ui,
    ctx: &Context,
    an: &mut Analysis,
    doc: &mut Document,
) -> (bool, Option<CsvDialect>) {
    let mut close = false;
    let mut new_csv = None;
    ui.horizontal(|ui| {
        ui.heading(crate::i18n::tr("Datos"));
        ui.label(RichText::new(an.format.name()).strong());
        let label = an.format.label();
        let prefix = format!("{} · ", an.format.name());
        ui.label(RichText::new(label.strip_prefix(&prefix).unwrap_or(&label)).weak());
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            close = ui
                .add(Button::new("×").frame(false))
                .on_hover_text("Cerrar el panel")
                .clicked();
        });
    });
    // CSV options (override the detected dialect).
    if let Format::Csv(d) = an.format {
        let mut nd = d;
        ui.horizontal_wrapped(|ui| {
            ui.label("Separador:");
            egui::ComboBox::from_id_salt("csv-delim")
                .selected_text(delimiter_name(nd.delimiter))
                .width(110.0)
                .show_ui(ui, |ui| {
                    for c in *b",;\t|" {
                        ui.selectable_value(&mut nd.delimiter, c, delimiter_name(c));
                    }
                });
            ui.checkbox(&mut nd.header, "Cabecera")
                .on_hover_text("La primera fila tiene los nombres de las columnas");
            ui.checkbox(&mut nd.decimal_comma, "Coma decimal")
                .on_hover_text("Los decimales se escriben 12,5");
            egui::ComboBox::from_id_salt("csv-quote")
                .selected_text(if nd.quote == b'"' {
                    "comillas \""
                } else {
                    "comillas '"
                })
                .width(90.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut nd.quote, b'"', "comillas \"");
                    ui.selectable_value(&mut nd.quote, b'\'', "comillas '");
                });
        });
        if nd != d {
            new_csv = Some(nd);
        }
    }
    let layout = an.job.layout();
    // SQL dump: table picker.
    if let Some((sql, sel)) = layout.as_ref().and_then(|l| l.sql()) {
        let mut pick = sel;
        ui.horizontal(|ui| {
            ui.label("Tabla:");
            let name = |i: usize| {
                let t = &sql.tables[i];
                format!(
                    "{}  ({} filas · {})",
                    t.name,
                    format::num(t.rows),
                    format::size(t.bytes)
                )
            };
            egui::ComboBox::from_id_salt("sql-table")
                .selected_text(
                    sql.tables
                        .get(sel)
                        .map_or(String::new(), |t| t.name.clone()),
                )
                .width(220.0)
                .show_ui(ui, |ui| {
                    for i in 0..sql.tables.len() {
                        ui.selectable_value(&mut pick, i, name(i));
                    }
                });
            ui.label(RichText::new(format!("{} tablas", sql.tables.len())).weak());
        });
        if pick != sel {
            an.select_table(ctx, pick);
        }
    }
    let records = an.schema.as_ref().map(|s| s.records).unwrap_or(0);
    ui.horizontal_wrapped(|ui| {
        if let Some(l) = &layout {
            let what = match &l.kind {
                RecordKind::Lines => "una por línea".to_string(),
                RecordKind::Array(c) => format!("elementos de {}", c.display()),
                RecordKind::Single => "el documento entero".to_string(),
                RecordKind::Csv(c) => format!("filas · {} columnas", c.columns.len()),
                RecordKind::Sql(s, t) => format!(
                    "filas de {}",
                    s.tables.get(*t).map_or("?", |t| t.name.as_str())
                ),
            };
            ui.label(format!("Registros: {what}"));
        }
        if records > 0 {
            ui.label(RichText::new(format!("· {} registros", format::num(records))).strong());
        }
        if let Some(s) = &an.schema {
            if s.errors > 0 {
                let msg = s.first_error.as_ref().map_or(String::new(), |(off, e)| {
                    format!("Primero en el byte {}: {e}", format::num(*off))
                });
                ui.label(
                    RichText::new(format!("· {} no válidos", format::num(s.errors)))
                        .color(ui.visuals().warn_fg_color),
                )
                .on_hover_text(msg);
            }
        }
    });
    match an.job.stage() {
        Stage::Layout | Stage::Schema if !an.job.is_finished() => {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new());
                let label = if an.job.stage() == Stage::Layout {
                    "Localizando registros…"
                } else {
                    "Analizando estructura…"
                };
                ui.add(
                    egui::ProgressBar::new(an.job.progress())
                        .text(format!("{label} {:.0} %", an.job.progress() * 100.0))
                        .desired_width(220.0),
                );
                if ui
                    .button("Detener")
                    .on_hover_text("Se queda con la estructura de lo analizado hasta ahora")
                    .clicked()
                {
                    an.job.cancel();
                }
            });
        }
        _ => {
            ui.horizontal(|ui| {
                if let Some(e) = an.job.elapsed() {
                    let partial = if an.schema.as_ref().is_some_and(|s| !s.complete) {
                        " (parcial)"
                    } else {
                        ""
                    };
                    ui.label(
                        RichText::new(
                            format!("Analizado en {:.2} s{partial}", e.as_secs_f64())
                                .replace('.', ","),
                        )
                        .weak(),
                    );
                }
                if ui.small_button("Reanalizar").clicked() {
                    an.restart(ctx, doc, an.format);
                }
            });
        }
    }
    if let Some(l) = layout.as_ref().filter(|l| l.single_too_big()) {
        ui.label(
            RichText::new(format!(
                "El documento es un único valor JSON de {} MB sin un array de registros: es demasiado grande para analizarlo y filtrarlo como un solo registro (máx. {} MB).",
                format::num(l.byte_len() >> 20),
                MAX_SINGLE_RECORD >> 20
            ))
            .color(ui.visuals().warn_fg_color),
        );
    }
    if doc.version() != an.version {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new("El documento ha cambiado desde el análisis.")
                    .color(ui.visuals().warn_fg_color),
            );
            if ui.small_button("Reanalizar").clicked() {
                an.restart(ctx, doc, an.format);
            }
        });
    }
    ui.separator();
    (close, new_csv)
}

struct TreeRow<'s> {
    depth: usize,
    name: String,
    path: Path,
    key: String,
    node: &'s SchemaNode,
    kids: bool,
}

fn flatten<'s>(
    node: &'s SchemaNode,
    prefix: &mut Vec<Seg>,
    depth: usize,
    open: &HashSet<String>,
    out: &mut Vec<TreeRow<'s>>,
) {
    let mut visit = |seg: Seg, name: String, child: &'s SchemaNode, out: &mut Vec<TreeRow<'s>>| {
        prefix.push(seg);
        let path = Path(prefix.clone());
        let key = path.to_string();
        let kids = !child.fields.is_empty() || child.items.is_some();
        let expanded = kids && open.contains(&key);
        out.push(TreeRow {
            depth,
            name,
            path,
            key,
            node: child,
            kids,
        });
        if expanded {
            flatten(child, prefix, depth + 1, open, out);
        }
        prefix.pop();
    };
    for (k, c) in &node.fields {
        visit(Seg::Key(k.clone()), k.clone(), c, out);
    }
    if let Some(it) = &node.items {
        visit(Seg::Each, "[ ] elementos".into(), it, out);
    }
}

fn structure(ui: &mut Ui, an: &mut Analysis) {
    if an.job.layout().is_some_and(|l| l.single_too_big()) {
        return;
    }
    let Some(schema) = an.schema.clone() else {
        ui.label(RichText::new("Analizando…").weak());
        return;
    };
    let tabular = an.tabular();
    #[cfg(feature = "e2e")]
    an.drawn.clear();
    let mut rows = Vec::new();
    // Root types when the records are not (only) objects.
    let root_types = schema.root.stats.types_seen();
    if !tabular && root_types.iter().any(|t| t.0 != JType::Object) {
        ui.horizontal_wrapped(|ui| {
            ui.label("Registro:");
            let total = schema.root.stats.count().max(1) as f64;
            for (t, n) in &root_types {
                badge(ui, *t, format!("{} {}", t.label(), pct(*n as f64 / total)));
            }
        });
    }
    flatten(&schema.root, &mut Vec::new(), 0, &an.expanded, &mut rows);
    if rows.is_empty() {
        ui.label(
            RichText::new(if tabular {
                "Sin columnas"
            } else {
                "Los registros no tienen campos"
            })
            .weak(),
        );
    }
    let row_h = ui.spacing().interact_size.y;
    let mut toggle = None;
    let mut pick = None;
    let field_h = if an.field.is_some() {
        (ui.available_height() * 0.5).max(90.0)
    } else {
        0.0
    };
    ScrollArea::vertical()
        .id_salt("json-tree")
        .auto_shrink([false, false])
        .max_height(ui.available_height() - field_h)
        .show_rows(ui, row_h, rows.len(), |ui, range| {
            for r in &rows[range] {
                ui.horizontal(|ui| {
                    ui.add_space(r.depth as f32 * 14.0);
                    if r.kids {
                        let open = an.expanded.contains(&r.key);
                        if ui
                            .add(
                                Button::new(if open { "▾" } else { "▸" })
                                    .frame(false)
                                    .small(),
                            )
                            .clicked()
                        {
                            toggle = Some(r.key.clone());
                        }
                    } else {
                        ui.add_space(ui.spacing().icon_width * 0.8);
                    }
                    let sel = an.field.as_ref() == Some(&r.path);
                    let in_filter = an.has_field(&r.path);
                    let name = ui.selectable_label(sel, RichText::new(&r.name).monospace());
                    #[cfg(feature = "e2e")]
                    an.drawn.push((r.name.clone(), name.rect));
                    if name
                        .on_hover_text(format!(
                            "{}\n{}",
                            r.key,
                            if in_filter {
                                tr("Ya está en el filtro")
                            } else {
                                tr("Clic: añadir al filtro")
                            }
                        ))
                        .clicked()
                    {
                        pick = Some(r.path.clone());
                    }
                    let total = r.node.stats.count().max(1) as f64;
                    for (t, n) in r.node.stats.types_seen().into_iter().take(3) {
                        let txt = if n as f64 / total > 0.999 {
                            type_label(t, tabular).to_string()
                        } else {
                            format!("{} {}", type_label(t, tabular), pct(n as f64 / total))
                        };
                        badge(ui, t, txt);
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if in_filter {
                            ui.label(RichText::new("✓").small())
                                .on_hover_text(tr("Ya está en el filtro"));
                        } else {
                            let plus = ui
                                .add(Button::new("+").small())
                                .on_hover_text(tr("Añadir una condición sobre este campo"));
                            #[cfg(feature = "e2e")]
                            an.drawn.push((format!("+{}", r.name), plus.rect));
                            if plus.clicked() {
                                pick = Some(r.path.clone());
                            }
                        }
                        let (info, hover) = if tabular {
                            let s = &r.node.stats;
                            let filled = s.count() - s.of(JType::Null);
                            (
                                pct(filled as f64 / s.count().max(1) as f64),
                                format!("{} valores no vacíos", format::num(filled)),
                            )
                        } else {
                            (
                                match schema.presence(&r.path) {
                                    Some(p) => pct(p),
                                    None => format!("×{}", format::num(r.node.stats.count())),
                                },
                                format!("Presente {} veces", format::num(r.node.stats.count())),
                            )
                        };
                        ui.label(RichText::new(info).small().weak())
                            .on_hover_text(hover);
                    });
                });
            }
        });
    if let Some(k) = toggle {
        if !an.expanded.remove(&k) {
            an.expanded.insert(k);
        }
    }
    if let Some(p) = pick {
        if an.has_field(&p) && an.field.as_ref() == Some(&p) {
            // Already added: a click on the selected field hides its details.
            an.field = None;
        } else {
            let op = default_op(schema.node(&p));
            an.click_field(&p, op);
        }
    }
    if let Some(p) = an.field.clone() {
        ui.separator();
        field_details(ui, an, &schema, &p);
    }
}

fn field_details(ui: &mut Ui, an: &mut Analysis, schema: &Schema, path: &Path) {
    let Some(node) = schema.node(path) else {
        return;
    };
    let tabular = an.tabular();
    let s = &node.stats;
    let mut add: Option<(BOp, String)> = None;
    ScrollArea::vertical()
        .id_salt("json-field")
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(path.to_string()).monospace().strong());
                if tabular {
                    ui.label(
                        RichText::new(format!("tipo: {}", s.col_type().label()))
                            .small()
                            .weak(),
                    )
                    .on_hover_text("Tipo inferido de la columna: los filtros comparan con este tipo (números como números; con <, ≤, > y ≥, las fechas se comparan como fechas)");
                }
                if ui.small_button("+ filtro").clicked() {
                    add = Some((default_op(Some(node)), String::new()));
                }
            });
            let total = s.count().max(1) as f64;
            ui.horizontal_wrapped(|ui| {
                if tabular {
                    let empty = s.of(JType::Null);
                    ui.label(format!(
                        "{} valores · vacíos {}",
                        format::num(s.count()),
                        pct(empty as f64 / total)
                    ));
                } else {
                    match schema.presence(path) {
                        Some(p) => ui.label(format!(
                            "Presente en {} ({})",
                            pct(p),
                            format::num(s.count())
                        )),
                        None => ui.label(format!("{} elementos", format::num(s.count()))),
                    };
                }
                for (t, n) in s.types_seen() {
                    let r = ui.add(
                        Button::new(
                            RichText::new(format!("{} {}", type_label(t, tabular), pct(n as f64 / total)))
                                .small()
                                .color(type_color(t, ui.visuals().dark_mode)),
                        )
                        .small(),
                    );
                    if r.on_hover_text(format!(
                        "{} valores · clic: filtrar por tipo",
                        format::num(n)
                    ))
                    .clicked()
                    {
                        add = Some((BOp::Is, t.query_word().to_string()));
                    }
                }
            });
            if let (Some(a), Some(b)) = (s.num_min, s.num_max) {
                ui.label(format!("Números: mín. {} · máx. {}", number(a), number(b)));
            }
            if let (Some(a), Some(b)) = (s.str_len_min, s.str_len_max) {
                ui.label(format!(
                    "Longitud del texto: {} – {} caracteres",
                    format::num(a),
                    format::num(b)
                ));
            }
            if let (Some(a), Some(b)) = (s.arr_len_min, s.arr_len_max) {
                let arrays = s.of(JType::Array).max(1);
                let avg = s.arr_len_sum as f64 / arrays as f64;
                ui.label(format!(
                    "Elementos por array: {} – {} (media {})",
                    format::num(a),
                    format::num(b),
                    format!("{avg:.1}").replace('.', ",")
                ));
            }
            if node.extra_keys > 0 {
                ui.label(
                    RichText::new(format!(
                        "{} claves más no se detallan (demasiados campos distintos)",
                        format::num(node.extra_keys)
                    ))
                    .weak(),
                );
            }
            let top = s.top_values(TOP_VALUES);
            if !top.is_empty() {
                let note = if s.values_truncated {
                    format!(
                        " (muestra: {} distintos o más)",
                        format::num(s.distinct() as u64)
                    )
                } else {
                    format!(" ({} distintos)", format::num(s.distinct() as u64))
                };
                ui.label(RichText::new(format!("Valores más frecuentes{note}")).weak());
                // Compact chips: value + share; click adds «campo = valor».
                ui.horizontal_wrapped(|ui| {
                    for v in top {
                        let lit = v.literal.to_string();
                        let mut shown: String = lit.chars().take(40).collect();
                        if shown.len() < lit.len() {
                            shown.push('…');
                        }
                        let text = format!("{shown}  {}", pct(v.count as f64 / total));
                        let r = ui
                            .add(Button::new(RichText::new(text).monospace()).small())
                            .on_hover_text(format!(
                                "{lit}
{} veces · clic: añadir «campo = valor» al filtro",
                                format::num(v.count)
                            ));
                        if r.clicked() {
                            add = Some((BOp::Eq, lit_input(&v.literal)));
                        }
                    }
                });
            }
        });
    if let Some((op, v)) = add {
        an.add_row(path, op, v);
    }
}

fn filter_ui(
    ui: &mut Ui,
    ctx: &Context,
    an: &mut Analysis,
    doc: &mut Document,
) -> Option<JsonAction> {
    if an.job.layout().is_some_and(|l| l.single_too_big()) {
        return None;
    }
    let mut action = None;
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.strong("Filtro");
        if an.builder_synced {
            let mut any = an.builder.any;
            ui.radio_value(&mut any, false, "todas (Y)")
                .on_hover_text("El registro debe cumplir todas las condiciones");
            ui.radio_value(&mut any, true, "alguna (O)")
                .on_hover_text("Basta con que cumpla una");
            if any != an.builder.any {
                an.builder.any = any;
                an.sync_query_from_builder();
            }
        } else {
            ui.label(RichText::new("consulta avanzada: edítala como texto").weak());
        }
    });
    let mut changed = false;
    if an.builder_synced {
        let mut remove = None;
        let paths = an.paths.clone();
        for (i, row) in an.builder.rows.iter_mut().enumerate() {
            ui.horizontal(|ui| {
                let w = (ui.available_width() * 0.42).clamp(110.0, 280.0);
                changed |= ui
                    .add(
                        TextEdit::singleline(&mut row.path)
                            .id_salt(("json-row-path", i))
                            .desired_width(w - 22.0)
                            .font(egui::TextStyle::Monospace)
                            .hint_text(".campo"),
                    )
                    .changed();
                ui.menu_button("▾", |ui| {
                    ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                        for p in &paths {
                            if ui.button(RichText::new(p).monospace()).clicked() {
                                row.path = p.clone();
                                changed = true;
                                ui.close();
                            }
                        }
                    });
                });
                egui::ComboBox::from_id_salt(("json-row-op", i))
                    .selected_text(row.op.label())
                    .width(110.0)
                    .show_ui(ui, |ui| {
                        for op in BOp::ALL {
                            changed |= ui.selectable_value(&mut row.op, op, op.label()).changed();
                        }
                    });
                if row.op == BOp::Is {
                    let cur = if row.value.is_empty() {
                        "string".to_string()
                    } else {
                        row.value.clone()
                    };
                    egui::ComboBox::from_id_salt(("json-row-type", i))
                        .selected_text(&cur)
                        .width(80.0)
                        .show_ui(ui, |ui| {
                            for t in TypeName::ALL {
                                changed |= ui
                                    .selectable_value(
                                        &mut row.value,
                                        t.word().to_string(),
                                        t.word(),
                                    )
                                    .changed();
                            }
                        });
                } else if row.op.needs_value() {
                    let hint = if row.op == BOp::Regex {
                        "^Ana"
                    } else {
                        "valor"
                    };
                    changed |= ui
                        .add(
                            TextEdit::singleline(&mut row.value)
                                .id_salt(("json-row-value", i))
                                .desired_width((ui.available_width() - 28.0).max(40.0))
                                .hint_text(hint),
                        )
                        .changed();
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add(Button::new("✕").small().frame(false))
                        .on_hover_text("Quitar condición")
                        .clicked()
                    {
                        remove = Some(i);
                    }
                });
            });
        }
        if let Some(i) = remove {
            an.builder.rows.remove(i);
            changed = true;
        }
        if ui.small_button("+ Condición").clicked() {
            let p = an.field.clone().unwrap_or_default();
            let path = if p.0.is_empty() {
                String::new()
            } else {
                p.to_string()
            };
            an.builder.rows.push(Row {
                path,
                op: BOp::Eq,
                value: String::new(),
            });
        }
        if changed {
            an.sync_query_from_builder();
        }
    }
    ui.horizontal(|ui| {
        ui.label(RichText::new("Consulta:").small().weak());
        let mut sql = an.sql_mode;
        ui.selectable_value(&mut sql, false, RichText::new("Filtro").small())
            .on_hover_text(
                "Sintaxis propia:\n.edad >= 30 and .nombre ~ \"^Ana\"\nexists(.email) and not (.estado in [\"baja\", \"bloqueado\"])\n.pedidos[].total > 100   (algún elemento)\nall(.pedidos[].total > 100)   (todos)\nlength(.tags) > 2 · .ciudad icontains \"barna\" · .x is number\nColumnas CSV/SQL: .\"nombre completo\", .[2] (índice desde 0)",
            );
        ui.selectable_value(&mut sql, true, RichText::new("SQL").small())
            .on_hover_text(
                "Sintaxis SQL (se detecta sola al escribir):\nedad > 30 AND ciudad = 'Madrid'\nSELECT nombre, edad FROM clientes WHERE edad BETWEEN 18 AND 65 ORDER BY edad DESC LIMIT 10\nnombre LIKE 'Ana%' · email IS NOT NULL · estado IN ('a', 'b')\nlower(ciudad) = 'bcn' · CAST(cp AS INT) > 8000 · user.address.city = 'Bcn'\nSELECT ciudad, COUNT(*), AVG(edad) GROUP BY ciudad ORDER BY 2 DESC",
            );
        if sql != an.sql_mode {
            an.set_sql_mode(sql);
        }
    });
    let running = an.run.as_ref().is_some_and(|r| !r.job.is_finished());
    let hint = if an.sql_mode {
        "edad > 30 AND ciudad = 'Madrid'"
    } else {
        ".campo == \"valor\" and .otro > 10"
    };
    let r = ui.add(
        TextEdit::multiline(&mut an.query)
            .id_salt("json-query")
            .font(egui::TextStyle::Monospace)
            .desired_rows(2)
            .desired_width(f32::INFINITY)
            .hint_text(hint),
    );
    let mut run = false;
    if r.changed() {
        an.sync_builder_from_query();
    }
    if r.has_focus() && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Enter)) {
        run = true;
    }
    if let Some(e) = &an.query_error {
        ui.label(RichText::new(e).color(ui.visuals().error_fg_color).small());
    }
    let layout_ready = an.job.layout().is_some();
    ui.horizontal(|ui| {
        let can = layout_ready && !running && !an.query.trim().is_empty();
        run |= ui
            .add_enabled(can, Button::new(RichText::new("Filtrar").strong()))
            .on_hover_text("Intro en la consulta")
            .on_disabled_hover_text(if layout_ready {
                "Escribe una condición"
            } else {
                "Esperando a localizar los registros…"
            })
            .clicked();
        if running && ui.button("Cancelar").clicked() {
            if let Some(r) = &an.run {
                r.job.cancel();
            }
        }
        if ui
            .add_enabled(
                !an.query.is_empty() || an.run.is_some(),
                Button::new("Limpiar"),
            )
            .clicked()
        {
            an.clear();
        }
        let can_export =
            an.run.as_ref().is_some_and(|r| {
                r.job.is_finished() && !r.job.was_cancelled() && r.job.matched() > 0
            }) && an.export.is_none();
        let formats = an.export_formats();
        ui.add_enabled_ui(can_export, |ui| {
            ui.menu_button("Exportar ▾", |ui| {
                for (f, label) in formats {
                    if ui.button(label).clicked() {
                        action = an.start_export(ctx, doc, f);
                        ui.close();
                    }
                }
            });
        });
    });
    if run && layout_ready && !running {
        an.run_filter(ctx);
    }
    if let Some(ex) = &an.export {
        let res = ex.job.take_result();
        match res {
            None => {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new());
                    ui.label(format!(
                        "Exportando… {} registros",
                        format::num(ex.job.written())
                    ));
                    if ui.small_button("Cancelar").clicked() {
                        ex.job.cancel();
                    }
                });
            }
            Some(Ok(n)) => {
                action = Some(JsonAction::Open(
                    ex.job.path.clone(),
                    format!(
                        "Exportados {} registros como {}",
                        format::num(n),
                        ex.format.label()
                    ),
                ));
                an.export = None;
            }
            Some(Err(e)) => {
                action = Some(JsonAction::Message(format!("No se pudo exportar: {e}")));
                an.export = None;
            }
        }
    }
    ui.separator();
    if let Some(a) = results(ui, an, doc) {
        action = Some(a);
    }
    action
}

fn aggregate_table(ui: &mut Ui, t: &AggTable) {
    let font = egui::TextStyle::Monospace;
    let widths: Vec<usize> = (0..t.headers.len())
        .map(|c| {
            std::iter::once(&t.headers[c])
                .chain(t.rows.iter().map(|r| &r[c]))
                .map(|s| s.chars().count().min(40))
                .max()
                .unwrap_or(1)
        })
        .collect();
    let line = |row: &[String]| -> String {
        row.iter()
            .zip(&widths)
            .map(|(s, w)| {
                let s: String = s.chars().take(40).collect();
                format!("{s:<w$}")
            })
            .collect::<Vec<_>>()
            .join("  │ ")
    };
    ScrollArea::both()
        .id_salt("json-agg")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.label(
                RichText::new(line(&t.headers))
                    .text_style(font.clone())
                    .strong(),
            );
            for r in &t.rows {
                ui.add(
                    egui::Label::new(RichText::new(line(r)).text_style(font.clone()))
                        .selectable(true)
                        .wrap_mode(egui::TextWrapMode::Extend),
                );
            }
        });
}

fn results(ui: &mut Ui, an: &mut Analysis, doc: &Document) -> Option<JsonAction> {
    let run = an.run.as_ref()?;
    let n = run.job.matched();
    let finished = run.job.is_finished();
    let table = if finished { run.job.table() } else { None };
    ui.horizontal_wrapped(|ui| {
        if !finished {
            ui.add(egui::Spinner::new());
            let what = if run.plan.aggregate.is_some() {
                format!("{} registros agrupados", format::num(n))
            } else if !run.plan.order.is_empty() {
                format!("ordenando {} registros", format::num(n))
            } else {
                format!("{} registros", format::num(n))
            };
            ui.label(RichText::new(format!("{what} · {:.0} %", run.job.progress() * 100.0)).strong());
        } else if let Some(e) = run.job.error() {
            ui.label(RichText::new(e).color(ui.visuals().error_fg_color));
        } else if run.job.was_cancelled() {
            ui.label(RichText::new(format!("{} registros (cancelado)", format::num(n))).strong());
        } else if let Some(t) = &table {
            let secs = run.job.elapsed().map_or(String::new(), |e| format!(" en {:.2} s", e.as_secs_f64()).replace('.', ","));
            ui.label(RichText::new(format!("{} filas · {} registros agregados{secs}", format::num(t.rows.len() as u64), format::num(run.job.folded()))).strong());
            if t.truncated {
                ui.label(RichText::new(format!("· más de {} grupos: se descartan los nuevos", format::num(myedit_json::MAX_GROUPS as u64))).color(ui.visuals().warn_fg_color));
            }
        } else if run.job.limit_reached() {
            let secs = run.job.elapsed().map_or(String::new(), |e| format!(" en {:.2} s", e.as_secs_f64()).replace('.', ","));
            ui.label(RichText::new(format!("{} registros (LIMIT alcanzado: búsqueda detenida){secs}", format::num(n))).strong());
        } else {
            let of = run.job.records().map_or(String::new(), |r| format!(" de {}", format::num(r)));
            let secs = run.job.elapsed().map_or(String::new(), |e| format!(" en {:.2} s", e.as_secs_f64()).replace('.', ","));
            let ord = if run.job.is_ordered() { " (ordenados)" } else { "" };
            ui.label(RichText::new(format!("{} registros coinciden{of}{secs}{ord}", format::num(n))).strong());
        }
        let e = run.job.errors();
        if e > 0 {
            ui.label(RichText::new(format!("· {} no válidos", format::num(e))).color(ui.visuals().warn_fg_color));
        }
        let d = run.job.too_deep();
        if d > 0 {
            ui.label(RichText::new(format!("· {} con anidamiento demasiado profundo", format::num(d))).color(ui.visuals().warn_fg_color))
                .on_hover_text("Registros que anidan más niveles de los que se pueden evaluar; no se cuentan como JSON no válido");
        }
        if run.dropped {
            ui.label(RichText::new(format!("· se listan los primeros {}", format::num(MAX_STORED_MATCHES as u64))).weak());
        }
    });
    if !finished {
        ui.add(egui::ProgressBar::new(run.job.progress()).desired_height(4.0));
    }
    if let Some(t) = table {
        aggregate_table(ui, &t);
        return None;
    }
    let row_h = ui.text_style_height(&egui::TextStyle::Monospace) + 4.0;
    let mut clicked = None;
    let total = run.matches.len();
    let digits = run
        .matches
        .iter()
        .map(|m| m.line)
        .max()
        .map_or(1, |l| (l + 1).to_string().len());
    let font = egui::TextStyle::Monospace;
    let tabular = an.tabular();
    let cols = &run.plan.columns;
    ScrollArea::both()
        .id_salt("json-results")
        .auto_shrink([false, false])
        .show_rows(ui, row_h, total, |ui, range| {
            for i in range {
                let m = &run.matches[i];
                let body = if !cols.is_empty() {
                    let bytes = an
                        .snap
                        .read(m.range.start..m.range.end.min(m.range.start + PREVIEW_READ));
                    project_record(&run.layout, cols, &bytes, m.meta).map_or_else(
                        || one_line(&bytes, 180),
                        |v| {
                            let s = v
                                .iter()
                                .map(|(_, t)| t.as_str())
                                .collect::<Vec<_>>()
                                .join(" · ");
                            one_line(s.as_bytes(), 180)
                        },
                    )
                } else {
                    let head = an
                        .snap
                        .read(m.range.start..m.range.end.min(m.range.start + 600));
                    if tabular {
                        one_line(&head, 180)
                    } else {
                        myedit_json::preview(&head, 180)
                    }
                };
                let text = format!("{:>w$}  {body}", m.line + 1, w = digits);
                let r = ui.add(
                    egui::Button::selectable(
                        an.selected == Some(i),
                        RichText::new(text).text_style(font.clone()),
                    )
                    .wrap_mode(egui::TextWrapMode::Extend),
                );
                if r.clicked() {
                    clicked = Some(i);
                }
            }
        });
    let i = clicked?;
    an.selected = Some(i);
    let m = &an.run.as_ref()?.matches[i];
    if doc.version() != an.version {
        return Some(JsonAction::Message("El documento ha cambiado desde el análisis: pulsa «Reanalizar» para ir a los registros".into()));
    }
    Some(JsonAction::Select(m.range.clone()))
}

fn preview_pane(ui: &mut Ui, an: &mut Analysis) {
    let Some(i) = an.selected else { return };
    let Some(run) = an.run.as_ref() else { return };
    let Some(m) = run.matches.get(i) else {
        return;
    };
    let tabular = an.tabular();
    if an.preview.as_ref().is_none_or(|p| p.0 != i) {
        let end = m.range.end.min(m.range.start + PREVIEW_READ);
        let bytes = an.snap.read(m.range.start..end);
        let cut = end < m.range.end;
        let p = if !run.plan.columns.is_empty() && !cut {
            project_record(&run.layout, &run.plan.columns, &bytes, m.meta)
                .map(|v| Preview::Fields(v.into_iter().map(|(k, t)| (k, t, false)).collect()))
        } else if (tabular || an.preview_table) && !cut {
            record_fields(&run.layout, &bytes, m.meta).map(Preview::Fields)
        } else {
            None
        };
        let p = p.unwrap_or_else(|| {
            if tabular {
                Preview::Text(String::from_utf8_lossy(&bytes).into_owned(), cut)
            } else {
                let (text, c) = myedit_json::pretty(&bytes, PREVIEW_OUT);
                Preview::Text(text, c || cut)
            }
        });
        an.preview = Some((i, p));
    }
    let mut toggle = false;
    let (_, p) = an.preview.as_ref().unwrap();
    ui.horizontal(|ui| {
        ui.strong(format!("Registro · línea {}", format::num(m.line + 1)));
        ui.label(RichText::new(format!("byte {}", format::num(m.range.start))).weak());
        ui.label(RichText::new(format::size(m.range.end - m.range.start)).weak());
        if let Preview::Text(_, true) = p {
            ui.label(RichText::new("(vista recortada)").weak());
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui.small_button("Copiar").clicked() {
                let text = match p {
                    Preview::Text(t, _) => t.clone(),
                    Preview::Fields(f) => f
                        .iter()
                        .map(|(k, v, _)| format!("{k}\t{v}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                };
                ui.ctx().copy_text(text);
            }
            if !tabular && run.plan.columns.is_empty() {
                let label = if an.preview_table {
                    "Ver JSON"
                } else {
                    "Ver tabla"
                };
                if ui.small_button(label).clicked() {
                    toggle = true;
                }
            }
        });
    });
    ScrollArea::both()
        .id_salt("json-preview-text")
        .auto_shrink([false, false])
        .show(ui, |ui| match p {
            Preview::Text(text, _) => {
                ui.add(
                    egui::Label::new(RichText::new(text.as_str()).monospace())
                        .wrap_mode(egui::TextWrapMode::Extend)
                        .selectable(true),
                );
            }
            Preview::Fields(f) => {
                egui::Grid::new("json-preview-grid")
                    .striped(true)
                    .num_columns(2)
                    .show(ui, |ui| {
                        for (k, v, null) in f {
                            ui.label(RichText::new(k).monospace().strong());
                            let t = if *null {
                                RichText::new(if tabular { "(vacío)" } else { "null" })
                                    .weak()
                                    .italics()
                            } else {
                                RichText::new(v).monospace()
                            };
                            ui.add(
                                egui::Label::new(t)
                                    .selectable(true)
                                    .wrap_mode(egui::TextWrapMode::Extend),
                            );
                            ui.end_row();
                        }
                    });
            }
        });
    if toggle {
        an.preview_table = !an.preview_table;
        an.preview = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builder_round_trips_through_text() {
        let b = Builder {
            any: false,
            rows: vec![
                Row {
                    path: ".edad".into(),
                    op: BOp::Ge,
                    value: "30".into(),
                },
                Row {
                    path: ".nombre".into(),
                    op: BOp::Regex,
                    value: "^Ana".into(),
                },
                Row {
                    path: ".email".into(),
                    op: BOp::Exists,
                    value: String::new(),
                },
                Row {
                    path: ".ciudad".into(),
                    op: BOp::IContains,
                    value: "bar".into(),
                },
                Row {
                    path: ".cp".into(),
                    op: BOp::Eq,
                    value: "\"08001\"".into(),
                },
            ],
        };
        let e = b.to_expr().unwrap().unwrap();
        let text = e.to_string();
        assert_eq!(text, ".edad >= 30 and .nombre ~ \"^Ana\" and exists(.email) and .ciudad icontains \"bar\" and .cp == \"08001\"");
        let back = Builder::from_expr(&parse_query(&text).unwrap()).unwrap();
        assert!(back.rows == b.rows);
        // The same builder through SQL text.
        let sql = to_sql(&e).unwrap();
        assert_eq!(sql, "edad >= 30 AND nombre REGEXP '^Ana' AND exists(email) AND ciudad ILIKE '%bar%' AND cp = '08001'");
        let back = Builder::from_expr(&parse_sql(&sql).unwrap().where_.unwrap()).unwrap();
        assert!(back.rows == b.rows);
        assert!(Builder::from_expr(&parse_query("not .a == 1").unwrap()).is_none());
        assert!(
            Builder::from_expr(&parse_query(".a == 1 or (.b == 2 and .c == 3)").unwrap()).is_none()
        );
        let or = Builder::from_expr(&parse_query(".a == 1 or .b == \"x\"").unwrap()).unwrap();
        assert!(or.any && or.rows[1].value == "x");
        assert!(Row {
            path: "a".into(),
            op: BOp::Eq,
            value: "1".into()
        }
        .to_cond()
        .is_err());
    }

    fn wait_layout(an: &Analysis) {
        let t = std::time::Instant::now();
        while an.job.layout().is_none() || !an.job.is_finished() {
            assert!(t.elapsed().as_secs() < 120, "analysis timeout");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    const SQL_DUMP: &str = "CREATE TABLE `gente` (`id` int, `nombre` varchar(20));\n\
INSERT INTO `gente` VALUES (1,'Ana'),(2,'Luis');\n";

    /// One click on a field adds it to the filter; a second click does not
    /// add it again (CSV and JSON trees share the code).
    #[test]
    fn one_click_adds_a_field_once() {
        let ctx = Context::default();
        for (name, text, field) in [
            ("a.csv", "id,ciudad\n1,Madrid\n2,Bcn\n", ".ciudad"),
            (
                "a.jsonl",
                "{\"a\":1,\"b\":\"x\"}\n{\"a\":2,\"b\":\"y\"}\n",
                ".b",
            ),
            ("a.sql", SQL_DUMP, ".nombre"),
        ] {
            let mut doc = Document::from_text(text);
            let hint = std::path::Path::new(name);
            let f = detect_format(Some(hint), text.as_bytes(), text.len() as u64)
                .unwrap_or_else(|| panic!("{name}: format"));
            let mut an = Analysis::start(&ctx, &mut doc, f);
            wait_layout(&an);
            an.poll(&ctx);
            let p = parse_path(field).unwrap();
            assert!(!an.has_field(&p));
            an.click_field(&p, BOp::Eq);
            assert!(an.has_field(&p), "{name}: {field}");
            assert_eq!(an.field.as_ref(), Some(&p));
            an.click_field(&p, BOp::Eq);
            assert_eq!(an.builder.rows.len(), 1, "{name}: {field} added twice");
        }
    }

    #[test]
    fn syntax_toggle_and_sql_runs() {
        let ctx = Context::default();
        let text = "id,ciudad,edad\n1,Madrid,40\n2,Bcn,20\n3,Madrid,25\n";
        let mut doc = Document::from_text(text);
        let f = detect_format(None, text.as_bytes(), text.len() as u64).unwrap();
        let mut an = Analysis::start(&ctx, &mut doc, f);
        wait_layout(&an);
        an.poll(&ctx);
        an.add_row(&parse_path(".edad").unwrap(), BOp::Gt, "30".into());
        assert_eq!(an.query, ".edad > 30");
        an.set_sql_mode(true);
        assert_eq!(an.query, "edad > 30");
        an.set_sql_mode(false);
        assert_eq!(an.query, ".edad > 30");
        // Typing SQL switches the syntax and keeps the builder in sync.
        an.query = "ciudad = 'Madrid' AND edad >= 25".into();
        an.sync_builder_from_query();
        assert!(an.sql_mode && an.builder_synced && an.builder.rows.len() == 2);
        an.run_filter(&ctx);
        let t = std::time::Instant::now();
        while !an.run.as_ref().unwrap().job.is_finished() {
            assert!(t.elapsed().as_secs() < 30);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        an.poll(&ctx);
        assert_eq!(an.run.as_ref().unwrap().matches.len(), 2);
        // A full SELECT is not shown in the builder but runs.
        an.query = "SELECT ciudad, COUNT(*) GROUP BY ciudad ORDER BY 2 DESC".into();
        an.sync_builder_from_query();
        assert!(an.sql_mode && !an.builder_synced && an.query_error.is_none());
        an.run_filter(&ctx);
        let t = std::time::Instant::now();
        while !an.run.as_ref().unwrap().job.is_finished() {
            assert!(t.elapsed().as_secs() < 30);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let table = an.run.as_ref().unwrap().job.table().unwrap();
        assert_eq!(table.rows[0], ["Madrid", "2"]);
        // Errors show position and a Spanish message.
        an.query = "SELECT * WHERE edad >".into();
        an.sync_builder_from_query();
        an.run_filter(&ctx);
        assert!(
            an.query_error
                .as_deref()
                .is_some_and(|e| e.starts_with("Columna 22:")),
            "{:?}",
            an.query_error
        );
    }

    #[test]
    fn closing_the_panel_cancels_running_filters() {
        let ctx = Context::default();
        let mut text = String::new();
        for i in 0..400_000 {
            text.push_str(&format!(
                "{{\"id\":{i},\"name\":\"n{i}\",\"tags\":[1,2,3]}}\n"
            ));
        }
        let mut doc = Document::from_text(&text);
        let mut an = Analysis::start(&ctx, &mut doc, myedit_json::Mode::Lines);
        let t = std::time::Instant::now();
        while an.job.layout().is_none() {
            assert!(t.elapsed().as_secs() < 120, "layout timeout");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // A slow filter (regex on every record) that is still running.
        an.query = ".name ~ \"^n(\\d)+$\" and length(.tags) == 3".into();
        an.run_filter(&ctx);
        assert!(an.run.is_some());
        let mut panel = JsonPanel {
            open: false,
            ..Default::default()
        };
        panel.tabs.insert(
            1,
            TabJson {
                key: (None, 0),
                checked_at: 0.0,
                detected: Some(Format::Json(myedit_json::Mode::Lines)),
                csv_override: None,
                analysis: Some(an),
            },
        );
        panel.cancel_filters();
        let run = panel.tabs[&1]
            .analysis
            .as_ref()
            .unwrap()
            .run
            .as_ref()
            .unwrap();
        assert!(run.job.is_finished() || run.job.was_cancelled());
        let t = std::time::Instant::now();
        while !run.job.is_finished() {
            assert!(t.elapsed().as_secs() < 30, "cancelled filter must stop");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Closing a tab drops its state (and the job, which cancels it).
        let mut panel = panel;
        panel.tabs.retain(|id, _| [2u64].contains(id));
        assert!(panel.tabs.is_empty());
    }

    #[test]
    fn commands_are_listed() {
        let cmds = records_commands();
        assert!(cmds
            .iter()
            .all(|c| c.id.starts_with("datos.") && !c.name.is_empty()));
        let mut p = JsonPanel::default();
        (cmds[0].run)(&mut p);
        assert!(p.open);
        (cmds[1].run)(&mut p);
        assert_eq!(p.pending, [Pending::Run]);
    }

    #[test]
    fn helpers() {
        assert_eq!(pct(1.0), "100 %");
        assert_eq!(pct(0.375), "37,5 %");
        assert_eq!(number(-1234.0), "-1.234");
        assert_eq!(number(2.5), "2,5");
        assert_eq!(lit_input(&Lit::Str("12".into())), "\"12\"");
        assert_eq!(lit_input(&Lit::Str("Ana".into())), "Ana");
        assert_eq!(one_line(b"a\nb\tc", 10), "a⏎b→c");
    }
}
