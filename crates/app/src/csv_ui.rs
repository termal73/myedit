//! CSV / TSV mode of a tab (menu "CSV"): the grid view ([`CsvView`]),
//! formats (comma, semicolon, tab, pipe, user-defined), frozen panes,
//! column tools, sort / dedupe, conversions, background validation with a
//! problems list, pivot / unpivot, join and statistics.
//!
//! Child module of `app`. Every rewrite of the document runs in a worker
//! thread on a snapshot ([`myedit_csv`]) and is installed as one undo step
//! ([`myedit_core::Document::apply_replace_plan`]); outputs that make a new
//! document (pivot, join, statistics, extract…) are written to a temp file
//! and opened in a new tab.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};

use eframe::egui::{self, Context, RichText, ScrollArea, TextEdit, Ui};
use myedit_core::{LoadState, ReplacePlan, Snapshot};
use myedit_csv::extsort::SortConfig;
use myedit_csv::join::{JoinKind, JoinSpec};
use myedit_csv::ops::{self, FillKind, QuoteMode, RowOp, SplitMode};
use myedit_csv::pivot::{Agg, PivotSpec, UnpivotSpec};
use myedit_csv::sort::{KeyType, SortKeySpec, SortSpec};
use myedit_csv::validate::{Report, ValidationJob};
use myedit_csv::{dialect_name, CsvDialect, CsvError};
use serde::{Deserialize, Serialize};

use super::app_commands::AppRegistry;
use super::MyEditApp;
use crate::commands::{Command, Menu, Scope};
use crate::csvgrid::{read_rows, CellPos, CsvAction, CsvConfig, CsvOutput, CsvView, HeaderLabels};
use crate::editor::EditorOutput;

/// Outputs up to this size open as an untitled document; bigger ones open
/// the temp file.
const INLINE_OUTPUT: u64 = 32 << 20;
/// Revalidate this long after the last edit (seconds).
const VALIDATE_DELAY: f64 = 1.5;
/// Problems listed (and marked in the gutter).
const LIST_PROBLEMS: usize = 10_000;

/// CSV settings (`settings.json`, key `csv`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CsvSettings {
    /// `.csv` `.tsv` `.tab` `.psv` files open in CSV mode.
    pub auto_mode: bool,
    /// User-defined formats.
    pub formats: Vec<UserFormat>,
}

impl Default for CsvSettings {
    fn default() -> Self {
        CsvSettings {
            auto_mode: true,
            formats: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserFormat {
    pub name: String,
    pub delimiter: String,
    pub quote: String,
    pub header: bool,
}

impl UserFormat {
    fn dialect(&self) -> Option<CsvDialect> {
        let d = single_byte(&self.delimiter)?;
        let q = if self.quote.is_empty() {
            b'"'
        } else {
            single_byte(&self.quote)?
        };
        Some(CsvDialect {
            delimiter: d,
            quote: q,
            header: self.header,
            decimal_comma: d != b',',
        })
    }
}

/// One ASCII character (`\t` written as `\t` or "tab").
fn single_byte(s: &str) -> Option<u8> {
    match s {
        "\\t" | "tab" | "TAB" => return Some(b'\t'),
        _ => {}
    }
    let b = s.as_bytes();
    (b.len() == 1 && b[0].is_ascii() && b[0] != b'\n' && b[0] != b'\r').then(|| b[0])
}

/// CSV state of one tab.
#[derive(Default)]
pub(super) struct TabCsv {
    pub view: Option<CsvView>,
    /// The automatic mode was decided for this document.
    pub decided: bool,
    validation: Option<ValidationJob>,
    /// Last finished validation and its document version.
    pub report: Option<(u64, Arc<Report>)>,
    pub problem_lines: BTreeSet<u64>,
    validate_at: Option<f64>,
}

impl TabCsv {
    /// The report of the current version (record starts, problems).
    pub fn current_report(&self, version: u64) -> Option<&Report> {
        self.report
            .as_ref()
            .filter(|(v, _)| *v == version)
            .map(|(_, r)| r.as_ref())
    }
}

enum Done {
    /// A rewrite of the document (and its dialect afterwards).
    Plan(ReplacePlan, String, Option<CsvDialect>),
    /// A new document.
    Output(PathBuf, String, CsvDialect),
    Clipboard(String, String),
}

struct CsvJob {
    tab: u64,
    label: String,
    cancel: Arc<AtomicBool>,
    progress: Arc<AtomicU64>,
    total: u64,
    rx: mpsc::Receiver<Result<Done, CsvError>>,
    /// Cut columns: delete them once copied.
    then_delete: Option<BTreeSet<usize>>,
}

/// App-wide CSV state.
#[derive(Default)]
pub(super) struct CsvState {
    pub problems_open: bool,
    dialog: Option<CsvDialog>,
    job: Option<CsvJob>,
    /// Actions asked by the grids this frame.
    pub actions: Vec<(u64, CsvAction)>,
    /// The grid selection of this tab changed.
    pub sel_changed: Option<u64>,
}

#[derive(Clone)]
enum CsvDialog {
    Format {
        delim: String,
        quote: String,
        header: bool,
        save_as: String,
    },
    Combine {
        cols: BTreeSet<usize>,
        sep: String,
        header: String,
        keep: bool,
    },
    Split {
        col: usize,
        mode: usize,
        text: String,
        parts: usize,
        keep: bool,
        error: Option<String>,
    },
    Fill {
        col: usize,
        seq: bool,
        value: String,
        start: String,
        step: String,
        pad: usize,
        prefix: String,
        suffix: String,
        only_empty: bool,
    },
    Sort {
        keys: Vec<(usize, usize, bool)>,
        unique: bool,
    },
    Dedupe {
        cols: BTreeSet<usize>,
        ignore_case: bool,
    },
    Convert {
        target: usize,
        custom: String,
        quote_all: bool,
    },
    FromFixed {
        cuts: String,
        target: usize,
    },
    Pivot {
        rows: BTreeSet<usize>,
        col: Option<usize>,
        value: Option<usize>,
        agg: usize,
        total: bool,
    },
    Unpivot {
        ids: BTreeSet<usize>,
        values: BTreeSet<usize>,
        attr: String,
        value: String,
        skip_empty: bool,
    },
    Join {
        other: Option<u64>,
        keys: Vec<(usize, usize)>,
        kind: usize,
        ignore_case: bool,
    },
    AddHeader {
        names: String,
    },
    CombineLines {
        keys: BTreeSet<usize>,
        sep: String,
    },
    MoveCopy {
        to: usize,
        copy: bool,
    },
    EditCell {
        pos: CellPos,
        text: String,
    },
}

fn need_csv(a: &MyEditApp) -> Result<(), &'static str> {
    if a.tabs[a.active].csv.view.is_some() {
        Ok(())
    } else {
        Err("Activa el modo CSV (CSV › Modo CSV/TSV)")
    }
}

fn can_rewrite(a: &MyEditApp) -> Result<(), &'static str> {
    need_csv(a)?;
    let t = &a.tabs[a.active];
    let replacing = a.replace_job.as_ref().is_some_and(|j| j.tab == t.id);
    if let Some(r) = t.lock_reason(replacing) {
        Err(r)
    } else if a.csv.job.is_some() || a.transform_job.is_some() {
        Err("Ya hay una operación en curso")
    } else if !matches!(t.doc.load_state(), LoadState::Ready) {
        Err("El documento aún se está cargando")
    } else {
        Ok(())
    }
}

fn can_output(a: &MyEditApp) -> Result<(), &'static str> {
    need_csv(a)?;
    if a.csv.job.is_some() {
        Err("Ya hay una operación en curso")
    } else if !matches!(a.tabs[a.active].doc.load_state(), LoadState::Ready) {
        Err("El documento aún se está cargando")
    } else {
        Ok(())
    }
}

fn view(a: &MyEditApp) -> Option<&CsvView> {
    a.tabs[a.active].csv.view.as_ref()
}

fn view_mut(a: &mut MyEditApp) -> Option<&mut CsvView> {
    let i = a.active;
    a.tabs[i].csv.view.as_mut()
}

const FORMATS: [(&str, &str, u8); 4] = [
    ("csv.format.comma", "Formato: CSV (coma)", b','),
    ("csv.format.semicolon", "Formato: CSV (punto y coma)", b';'),
    ("csv.format.tab", "Formato: TSV (tabulador)", b'\t'),
    ("csv.format.pipe", "Formato: DSV (barra vertical |)", b'|'),
];

/// Registers the CSV menu.
pub(super) fn register(r: &mut AppRegistry) {
    let m = Menu::Csv;
    let c = |id, name, run: fn(&mut MyEditApp, &Context)| Command::new(id, name, m, run);
    r.add(
        c("csv.toggle", "Modo CSV/TSV (cuadrícula)", |a, _| {
            a.csv_toggle()
        })
        .keys(&["Ctrl+Alt+V"])
        .checked(|a| a.tabs[a.active].csv.view.is_some())
        .menu(10),
    );
    fn set_format(a: &mut MyEditApp, _: &Context, i: usize) {
        let d = FORMATS[i].2;
        a.csv_set_delimiter(d);
    }
    for (i, (id, name, d)) in FORMATS.iter().enumerate() {
        let _ = d;
        r.add(
            Command::with_arg(id, name, m, set_format, i)
                .radio(match i {
                    0 => |a: &MyEditApp| view(a).is_some_and(|v| v.dialect.delimiter == b','),
                    1 => |a: &MyEditApp| view(a).is_some_and(|v| v.dialect.delimiter == b';'),
                    2 => |a: &MyEditApp| view(a).is_some_and(|v| v.dialect.delimiter == b'\t'),
                    _ => |a: &MyEditApp| view(a).is_some_and(|v| v.dialect.delimiter == b'|'),
                })
                .menu(11)
                .submenu("Formato"),
        );
    }
    r.add(
        c(
            "csv.format.custom",
            "Formato definido por el usuario…",
            |a, _| a.csv_open_format(),
        )
        .menu(12)
        .submenu("Formato"),
    );
    r.add_widget(Menu::Csv, Some("Formato"), 13, |a, ui| {
        let formats = a.settings.csv.formats.clone();
        for f in formats {
            if ui
                .button(format!("{} («{}»)", f.name, f.delimiter))
                .clicked()
            {
                if let Some(d) = f.dialect() {
                    a.csv_set_dialect(d);
                }
                ui.close();
            }
        }
    });
    r.add(
        c("csv.header", "La primera fila es la cabecera", |a, _| {
            if let Some(v) = view_mut(a) {
                let mut d = v.dialect;
                d.header = !d.header;
                a.csv_set_dialect(d);
            }
        })
        .enabled(need_csv)
        .checked(|a| view(a).is_some_and(|v| v.dialect.header))
        .menu(14),
    );
    r.add(
        c(
            "csv.show_quotes",
            "Mostrar comillas (texto sin procesar)",
            |a, _| {
                if let Some(v) = view_mut(a) {
                    v.show_raw = !v.show_raw;
                }
            },
        )
        .enabled(need_csv)
        .checked(|a| view(a).is_some_and(|v| v.show_raw))
        .menu(14),
    );
    r.add(
        c(
            "csv.auto_mode",
            "Abrir .csv y .tsv en modo CSV",
            |a, ctx| {
                a.settings.csv.auto_mode = !a.settings.csv.auto_mode;
                a.mark_settings(ctx.input(|i| i.time));
            },
        )
        .checked(|a| a.settings.csv.auto_mode)
        .menu(14),
    );
    for (id, name, l) in [
        ("csv.labels.one", "Encabezados: 1, 2, 3…", HeaderLabels::One),
        (
            "csv.labels.letters",
            "Encabezados: A, B, C…",
            HeaderLabels::Letters,
        ),
        (
            "csv.labels.zero",
            "Encabezados: 0, 1, 2…",
            HeaderLabels::Zero,
        ),
    ] {
        fn run(a: &mut MyEditApp, _: &Context, i: usize) {
            let l = [HeaderLabels::One, HeaderLabels::Letters, HeaderLabels::Zero][i];
            if let Some(v) = view_mut(a) {
                v.labels = l;
            }
        }
        let i = l as usize;
        r.add(
            Command::with_arg(id, name, m, run, i)
                .enabled(need_csv)
                .radio(match l {
                    HeaderLabels::One => {
                        |a: &MyEditApp| view(a).is_some_and(|v| v.labels == HeaderLabels::One)
                    }
                    HeaderLabels::Letters => {
                        |a: &MyEditApp| view(a).is_some_and(|v| v.labels == HeaderLabels::Letters)
                    }
                    HeaderLabels::Zero => {
                        |a: &MyEditApp| view(a).is_some_and(|v| v.labels == HeaderLabels::Zero)
                    }
                })
                .menu(15)
                .submenu("Encabezados de columna"),
        );
    }
    // Freeze panes (0 to 4 rows / columns).
    fn freeze_rows(a: &mut MyEditApp, _: &Context, n: usize) {
        if let Some(v) = view_mut(a) {
            v.frozen_rows = n as u8;
        }
    }
    fn freeze_cols(a: &mut MyEditApp, _: &Context, n: usize) {
        if let Some(v) = view_mut(a) {
            v.frozen_cols = n as u8;
        }
    }
    const ROWS: [(&str, &str); 5] = [
        ("csv.freeze_rows.0", "Filas inmovilizadas: 0"),
        ("csv.freeze_rows.1", "Filas inmovilizadas: 1"),
        ("csv.freeze_rows.2", "Filas inmovilizadas: 2"),
        ("csv.freeze_rows.3", "Filas inmovilizadas: 3"),
        ("csv.freeze_rows.4", "Filas inmovilizadas: 4"),
    ];
    const COLS: [(&str, &str); 5] = [
        ("csv.freeze_cols.0", "Columnas inmovilizadas: 0"),
        ("csv.freeze_cols.1", "Columnas inmovilizadas: 1"),
        ("csv.freeze_cols.2", "Columnas inmovilizadas: 2"),
        ("csv.freeze_cols.3", "Columnas inmovilizadas: 3"),
        ("csv.freeze_cols.4", "Columnas inmovilizadas: 4"),
    ];
    r.add(
        c(
            "csv.freeze_here",
            "Inmovilizar hasta la celda actual",
            |a, _| a.csv_freeze_here(),
        )
        .enabled(need_csv)
        .menu(16)
        .submenu("Inmovilizar paneles"),
    );
    for (i, (id, name)) in ROWS.iter().enumerate() {
        r.add(
            Command::with_arg(id, name, m, freeze_rows, i)
                .enabled(need_csv)
                .menu(17)
                .submenu("Inmovilizar paneles"),
        );
    }
    for (i, (id, name)) in COLS.iter().enumerate() {
        r.add(
            Command::with_arg(id, name, m, freeze_cols, i)
                .enabled(need_csv)
                .menu(18)
                .submenu("Inmovilizar paneles"),
        );
    }

    // Cells.
    let cells = "Celdas";
    r.add(
        c("csv.edit_cell", "Editar celda… (F2)", |a, _| {
            a.csv_edit_cell_dialog()
        })
        .enabled(can_rewrite)
        .menu(20)
        .submenu(cells),
    );
    r.add(
        c(
            "csv.clear_cells",
            "Borrar el contenido de las celdas",
            |a, _| a.csv_clear_cells(),
        )
        .enabled(can_rewrite)
        .menu(20)
        .submenu(cells),
    );
    r.add(
        c("csv.select_column", "Seleccionar la columna", |a, _| {
            if let Some(v) = view_mut(a) {
                let c = v.cur.col;
                v.select_columns(std::iter::once(c).collect());
            }
            a.csv.sel_changed = Some(a.tabs[a.active].id);
        })
        .enabled(need_csv)
        .menu(21)
        .submenu(cells),
    );
    r.add(
        c("csv.next_cell", "Celda siguiente", |a, ctx| {
            a.csv_key(ctx, egui::Key::Tab, false)
        })
        .enabled(need_csv)
        .menu(22)
        .submenu(cells),
    );
    r.add(
        c("csv.prev_cell", "Celda anterior", |a, ctx| {
            a.csv_key(ctx, egui::Key::Tab, true)
        })
        .enabled(need_csv)
        .menu(22)
        .submenu(cells),
    );

    // Columns.
    let cols = "Columnas";
    r.add(
        c(
            "csv.insert_left",
            "Insertar columna a la izquierda",
            |a, ctx| a.csv_insert(ctx, false),
        )
        .enabled(can_rewrite)
        .menu(30)
        .submenu(cols),
    );
    r.add(
        c(
            "csv.insert_right",
            "Insertar columna a la derecha",
            |a, ctx| a.csv_insert(ctx, true),
        )
        .enabled(can_rewrite)
        .menu(30)
        .submenu(cols),
    );
    r.add(
        c("csv.add_column", "Añadir columna al final", |a, ctx| {
            let w = a.csv_width();
            a.csv_run_op(
                ctx,
                "Añadir columna",
                Box::new(ops::Permute::insert(w, "Nueva", "", w)),
                None,
            );
        })
        .enabled(can_rewrite)
        .menu(30)
        .submenu(cols),
    );
    r.add(
        c("csv.duplicate_columns", "Duplicar columnas", |a, ctx| {
            let (sel, w) = (a.csv_cols(), a.csv_width());
            a.csv_run_op(
                ctx,
                "Duplicar columnas",
                Box::new(ops::Permute::duplicate(&sel, w)),
                None,
            );
        })
        .enabled(can_rewrite)
        .menu(30)
        .submenu(cols),
    );
    r.add(
        c("csv.delete_columns", "Eliminar columnas", |a, ctx| {
            let (sel, w) = (a.csv_cols(), a.csv_width());
            a.csv_run_op(
                ctx,
                "Eliminar columnas",
                Box::new(ops::Permute::delete(&sel, w)),
                None,
            );
        })
        .enabled(can_rewrite)
        .menu(30)
        .submenu(cols),
    );
    r.add(
        c(
            "csv.move_left",
            "Mover columnas a la izquierda",
            |a, ctx| a.csv_shift(ctx, -1),
        )
        .enabled(can_rewrite)
        .menu(31)
        .submenu(cols),
    );
    r.add(
        c("csv.move_right", "Mover columnas a la derecha", |a, ctx| {
            a.csv_shift(ctx, 1)
        })
        .enabled(can_rewrite)
        .menu(31)
        .submenu(cols),
    );
    r.add(
        c("csv.move_copy", "Mover o copiar columnas…", |a, _| {
            let to = view(a).map_or(0, |v| v.cur.col);
            a.csv.dialog = Some(CsvDialog::MoveCopy { to, copy: false });
        })
        .enabled(can_rewrite)
        .menu(31)
        .submenu(cols),
    );
    r.add(
        c(
            "csv.extract_columns",
            "Extraer columnas a un documento nuevo",
            |a, ctx| a.csv_extract(ctx),
        )
        .enabled(can_output)
        .menu(31)
        .submenu(cols),
    );
    r.add(
        c("csv.copy_columns", "Copiar columnas", |a, ctx| {
            a.csv_copy_columns(ctx, false)
        })
        .enabled(can_output)
        .menu(32)
        .submenu(cols),
    );
    r.add(
        c("csv.cut_columns", "Cortar columnas", |a, ctx| {
            a.csv_copy_columns(ctx, true)
        })
        .enabled(can_rewrite)
        .menu(32)
        .submenu(cols),
    );
    r.add(
        c(
            "csv.paste_columns",
            "Pegar columnas (delante de la actual)",
            |a, ctx| {
                // The clipboard text arrives as a paste event: the grid turns it
                // into new columns (see csv_after_frame).
                a.csv_paste_columns_armed = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaste);
            },
        )
        .enabled(can_rewrite)
        .menu(32)
        .submenu(cols),
    );
    r.add(
        c("csv.combine", "Combinar columnas…", |a, _| {
            let cols = a.csv_cols();
            a.csv.dialog = Some(CsvDialog::Combine {
                cols,
                sep: " ".into(),
                header: String::new(),
                keep: false,
            });
        })
        .enabled(can_rewrite)
        .menu(33)
        .submenu(cols),
    );
    r.add(
        c("csv.split", "Dividir columna…", |a, _| {
            let col = view(a).map_or(0, |v| v.cur.col);
            a.csv.dialog = Some(CsvDialog::Split {
                col,
                mode: 0,
                text: " ".into(),
                parts: 0,
                keep: false,
                error: None,
            });
        })
        .enabled(can_rewrite)
        .menu(33)
        .submenu(cols),
    );
    r.add(
        c("csv.fill", "Rellenar columna…", |a, _| {
            let col = view(a).map_or(0, |v| v.cur.col);
            a.csv.dialog = Some(CsvDialog::Fill {
                col,
                seq: false,
                value: String::new(),
                start: "1".into(),
                step: "1".into(),
                pad: 0,
                prefix: String::new(),
                suffix: String::new(),
                only_empty: false,
            });
        })
        .enabled(can_rewrite)
        .menu(33)
        .submenu(cols),
    );
    r.add(
        c(
            "csv.flash_fill",
            "Flash Fill (rellenar según los ejemplos)",
            |a, ctx| a.csv_flash_fill(ctx),
        )
        .enabled(can_rewrite)
        .menu(33)
        .submenu(cols),
    );
    r.add(
        c("csv.trim", "Quitar espacios de las celdas", |a, ctx| {
            a.csv_map(ctx, "Quitar espacios", ops::trim_fn(0))
        })
        .enabled(can_rewrite)
        .menu(34)
        .submenu(cols),
    );
    r.add(
        c("csv.upper", "Columnas en MAYÚSCULAS", |a, ctx| {
            a.csv_map(ctx, "MAYÚSCULAS", Box::new(|s: &str| s.to_uppercase()))
        })
        .enabled(can_rewrite)
        .menu(34)
        .submenu(cols),
    );
    r.add(
        c("csv.lower", "Columnas en minúsculas", |a, ctx| {
            a.csv_map(ctx, "minúsculas", Box::new(|s: &str| s.to_lowercase()))
        })
        .enabled(can_rewrite)
        .menu(34)
        .submenu(cols),
    );
    r.add(
        c("csv.title", "Columnas en Tipo Título", |a, ctx| {
            a.csv_map(
                ctx,
                "Tipo Título",
                Box::new(myedit_core::transform::case::title),
            )
        })
        .enabled(can_rewrite)
        .menu(34)
        .submenu(cols),
    );
    r.add(
        c(
            "csv.clear_columns",
            "Borrar el contenido de las columnas",
            |a, ctx| a.csv_map(ctx, "Borrar columnas", Box::new(|_: &str| String::new())),
        )
        .enabled(can_rewrite)
        .menu(34)
        .submenu(cols),
    );
    r.add(
        c(
            "csv.delete_empty_columns",
            "Eliminar columnas vacías",
            |a, ctx| a.csv_delete_empty(ctx),
        )
        .enabled(can_rewrite)
        .menu(34)
        .submenu(cols),
    );
    r.add(
        c("csv.hide_columns", "Ocultar columnas", |a, _| {
            let sel = a.csv_cols();
            if let Some(v) = view_mut(a) {
                v.hidden.extend(sel);
                v.sel_cols.clear();
            }
        })
        .enabled(need_csv)
        .menu(35)
        .submenu(cols),
    );
    r.add(
        c(
            "csv.unhide_columns",
            "Mostrar todas las columnas",
            |a, _| {
                if let Some(v) = view_mut(a) {
                    v.hidden.clear();
                }
            },
        )
        .enabled(need_csv)
        .menu(35)
        .submenu(cols),
    );
    r.add(
        c(
            "csv.reset_width",
            "Restablecer el ancho de las columnas",
            |a, _| {
                let sel = a.csv_cols();
                if let Some(v) = view_mut(a) {
                    v.reset_width(&sel);
                }
            },
        )
        .enabled(need_csv)
        .menu(35)
        .submenu(cols),
    );
    r.add(
        c("csv.wider", "Ensanchar columnas", |a, _| {
            let sel = a.csv_cols();
            if let Some(v) = view_mut(a) {
                v.adjust_width(&sel, 2.0);
            }
        })
        .enabled(need_csv)
        .menu(35)
        .submenu(cols),
    );
    r.add(
        c("csv.narrower", "Estrechar columnas", |a, _| {
            let sel = a.csv_cols();
            if let Some(v) = view_mut(a) {
                v.adjust_width(&sel, -2.0);
            }
        })
        .enabled(need_csv)
        .menu(35)
        .submenu(cols),
    );
    r.add(
        c(
            "csv.align",
            "Alinear columnas (rellenar con espacios)",
            |a, ctx| a.csv_align(ctx, false),
        )
        .enabled(can_rewrite)
        .menu(36)
        .submenu(cols),
    );
    r.add(
        c(
            "csv.align_right",
            "Alinear columnas a la derecha",
            |a, ctx| a.csv_align(ctx, true),
        )
        .enabled(can_rewrite)
        .menu(36)
        .submenu(cols),
    );
    r.add(
        c(
            "csv.unalign",
            "Quitar la alineación (espacios de todas las celdas)",
            |a, ctx| {
                let d = a.csv_dialect();
                a.csv_run_op(
                    ctx,
                    "Quitar la alineación",
                    Box::new(ops::MapCells {
                        cols: None,
                        header: true,
                        f: ops::trim_fn(0),
                        dialect: d,
                    }),
                    None,
                );
            },
        )
        .enabled(can_rewrite)
        .menu(36)
        .submenu(cols),
    );

    // Sort.
    r.add(
        c(
            "csv.sort_asc",
            "Ordenar por la columna A → Z",
            |a, ctx| a.csv_quick_sort(ctx, false),
        )
        .enabled(can_rewrite)
        .menu(40),
    );
    r.add(
        c(
            "csv.sort_desc",
            "Ordenar por la columna Z → A",
            |a, ctx| a.csv_quick_sort(ctx, true),
        )
        .enabled(can_rewrite)
        .menu(40),
    );
    r.add(
        c(
            "csv.sort",
            "Ordenación avanzada (varias columnas)…",
            |a, _| {
                let col = view(a).map_or(0, |v| v.cur.col);
                a.csv.dialog = Some(CsvDialog::Sort {
                    keys: vec![(col, 0, false)],
                    unique: false,
                });
            },
        )
        .enabled(can_rewrite)
        .menu(40),
    );
    r.add(
        c(
            "csv.dedupe",
            "Quitar filas duplicadas por columnas…",
            |a, _| {
                let cols = a.csv_cols();
                a.csv.dialog = Some(CsvDialog::Dedupe {
                    cols,
                    ignore_case: false,
                });
            },
        )
        .enabled(can_rewrite)
        .menu(40),
    );
    r.add(
        c(
            "csv.sort_columns",
            "Ordenar las columnas por nombre (A → Z)",
            |a, ctx| a.csv_sort_columns(ctx, false),
        )
        .enabled(can_rewrite)
        .menu(41),
    );
    r.add(
        c(
            "csv.sort_columns_desc",
            "Ordenar las columnas por nombre (Z → A)",
            |a, ctx| a.csv_sort_columns(ctx, true),
        )
        .enabled(can_rewrite)
        .menu(41),
    );

    // Advanced.
    let adv = "Avanzado";
    r.add(
        c(
            "csv.same_columns",
            "Igualar el número de columnas",
            |a, ctx| a.csv_same_columns(ctx),
        )
        .enabled(can_rewrite)
        .menu(50)
        .submenu(adv),
    );
    r.add(
        c(
            "csv.remove_quotes",
            "Quitar comillas innecesarias",
            |a, ctx| {
                let d = a.csv_dialect();
                a.csv_run_op(
                    ctx,
                    "Quitar comillas innecesarias",
                    Box::new(ops::Requote {
                        mode: QuoteMode::Minimal,
                        dialect: d,
                    }),
                    None,
                );
            },
        )
        .enabled(can_rewrite)
        .menu(50)
        .submenu(adv),
    );
    r.add(
        c(
            "csv.quote_all",
            "Entrecomillar todas las celdas",
            |a, ctx| {
                let d = a.csv_dialect();
                a.csv_run_op(
                    ctx,
                    "Entrecomillar todo",
                    Box::new(ops::Requote {
                        mode: QuoteMode::All,
                        dialect: d,
                    }),
                    None,
                );
            },
        )
        .enabled(can_rewrite)
        .menu(50)
        .submenu(adv),
    );
    r.add(
        c(
            "csv.remove_newlines",
            "Quitar saltos de línea dentro de las celdas",
            |a, ctx| {
                let d = a.csv_dialect();
                a.csv_run_op(
                    ctx,
                    "Quitar saltos incrustados",
                    Box::new(ops::MapCells {
                        cols: None,
                        header: true,
                        f: ops::newline_fn(" ".into()),
                        dialect: d,
                    }),
                    None,
                );
            },
        )
        .enabled(can_rewrite)
        .menu(50)
        .submenu(adv),
    );
    r.add(
        c(
            "csv.combine_lines",
            "Combinar líneas con la misma clave…",
            |a, _| {
                let keys = a.csv_cols();
                a.csv.dialog = Some(CsvDialog::CombineLines {
                    keys,
                    sep: "; ".into(),
                });
            },
        )
        .enabled(can_rewrite)
        .menu(50)
        .submenu(adv),
    );
    r.add(
        c(
            "csv.transpose",
            "Transponer (filas ↔ columnas)",
            |a, ctx| a.csv_transpose(ctx),
        )
        .enabled(can_rewrite)
        .menu(51)
        .submenu(adv),
    );
    r.add(
        c("csv.add_header", "Añadir fila de cabecera…", |a, _| {
            let d = a.csv_dialect();
            let w = a.csv_width().max(1);
            let names: Vec<String> = (1..=w).map(|i| format!("Columna {i}")).collect();
            a.csv.dialog = Some(CsvDialog::AddHeader {
                names: myedit_csv::record::format_record(&names, &d),
            });
        })
        .enabled(can_rewrite)
        .menu(51)
        .submenu(adv),
    );
    r.add(
        c("csv.remove_header", "Quitar la primera fila", |a, ctx| {
            let mut d = a.csv_dialect();
            let op = ops::HeaderOp::Remove;
            d.header = false;
            a.csv_run_op(ctx, "Quitar la primera fila", Box::new(op), Some(d));
        })
        .enabled(can_rewrite)
        .menu(51)
        .submenu(adv),
    );
    r.add(
        c("csv.convert", "Convertir a otro formato…", |a, _| {
            a.csv.dialog = Some(CsvDialog::Convert {
                target: 0,
                custom: ";".into(),
                quote_all: false,
            });
        })
        .enabled(can_rewrite)
        .menu(52)
        .submenu(adv),
    );
    r.add(
        c(
            "csv.from_fixed",
            "Columnas de ancho fijo a CSV…",
            |a, _| a.csv_open_from_fixed(),
        )
        .enabled(|a| {
            let t = &a.tabs[a.active];
            if a.csv.job.is_some() {
                Err("Ya hay una operación en curso")
            } else if t.ws.read_only {
                Err(super::ws_app::LOCK_READ_ONLY)
            } else {
                Ok(())
            }
        })
        .menu(52)
        .submenu(adv),
    );
    r.add(
        c("csv.pivot", "Tabla dinámica…", |a, _| {
            let col = view(a).map_or(0, |v| v.cur.col);
            a.csv.dialog = Some(CsvDialog::Pivot {
                rows: std::iter::once(col).collect(),
                col: None,
                value: None,
                agg: 0,
                total: true,
            });
        })
        .enabled(can_output)
        .menu(53)
        .submenu(adv),
    );
    r.add(
        c(
            "csv.unpivot",
            "Anular dinamización (Unpivot)…",
            |a, _| {
                let ids = std::iter::once(0).collect();
                a.csv.dialog = Some(CsvDialog::Unpivot {
                    ids,
                    values: BTreeSet::new(),
                    attr: "atributo".into(),
                    value: "valor".into(),
                    skip_empty: false,
                });
            },
        )
        .enabled(can_output)
        .menu(53)
        .submenu(adv),
    );
    r.add(
        c("csv.join", "Combinar con otro CSV (Join)…", |a, _| {
            let col = view(a).map_or(0, |v| v.cur.col);
            let me = a.tabs[a.active].id;
            let other = a.tabs.iter().find(|t| t.id != me).map(|t| t.id);
            a.csv.dialog = Some(CsvDialog::Join {
                other,
                keys: vec![(col, 0)],
                kind: 0,
                ignore_case: false,
            });
        })
        .enabled(can_output)
        .menu(53)
        .submenu(adv),
    );
    r.add(
        c("csv.statistics", "Estadísticas por columna", |a, ctx| {
            a.csv_statistics(ctx)
        })
        .enabled(can_output)
        .menu(53)
        .submenu(adv),
    );

    // Validation and integration.
    r.add(
        c("csv.validate", "Comprobar la sintaxis CSV", |a, ctx| {
            let now = ctx.input(|i| i.time);
            let t = &mut a.tabs[a.active];
            t.csv.report = None;
            t.csv.validation = None;
            t.csv.validate_at = Some(now);
            a.csv.problems_open = true;
        })
        .enabled(need_csv)
        .menu(60),
    );
    r.add(
        c("csv.problems", "Lista de problemas CSV", |a, _| {
            a.csv.problems_open = !a.csv.problems_open
        })
        .enabled(need_csv)
        .checked(|a| a.csv.problems_open)
        .menu(60),
    );
    r.add(
        c("csv.next_problem", "Problema CSV siguiente", |a, _| {
            a.csv_next_problem()
        })
        .enabled(need_csv)
        .menu(60),
    );
    r.add(
        c(
            "csv.filter_column",
            "Filtrar por la columna actual",
            |a, _| a.csv_prefill(true, true),
        )
        .enabled(need_csv)
        .menu(61),
    );
    r.add(
        c(
            "csv.datos_column",
            "Consultar la columna en el panel Datos",
            |a, _| a.csv_prefill(false, true),
        )
        .enabled(need_csv)
        .menu(61),
    );
    let _ = Scope::Editor;
}

impl MyEditApp {
    // ------------------------------------------------------------------
    // Mode and format
    // ------------------------------------------------------------------

    fn csv_sniff(&self) -> CsvDialect {
        let t = &self.tabs[self.active];
        let len = t.doc.byte_len();
        let head = t.doc.bytes(0..len.min(myedit_json::SNIFF_BYTES));
        myedit_json::sniff_csv(t.doc.path(), &head, len)
            .or_else(|| {
                // Not detected: any delimiter at all (TSV first).
                myedit_json::sniff_csv(Some(std::path::Path::new("x.csv")), &head, len)
            })
            .unwrap_or_default()
    }

    pub(super) fn csv_toggle(&mut self) {
        let d = self.csv_sniff();
        let t = &mut self.tabs[self.active];
        t.csv.decided = true;
        match t.csv.view.take() {
            Some(v) => {
                // Back to text: caret at the cell.
                let rows = read_rows(&t.doc, v.cur.line, 1, &v.dialect);
                let off = rows
                    .first()
                    .and_then(|r| r.value_range(v.cur.col, &v.dialect))
                    .map_or_else(
                        || t.doc.offset_of_line(v.cur.line).unwrap_or(0),
                        |r| r.start,
                    );
                t.ed.set_caret(&mut t.doc, off, false);
                self.set_message("Modo CSV desactivado");
            }
            None => {
                let mut v = CsvView::new(d);
                // Start at the caret's record.
                if let Some(l) = t.doc.line_of_offset(t.ed.caret()) {
                    v.goto(CellPos { line: l, col: 0 }, false);
                    v.top_line = l.saturating_sub(5);
                }
                t.csv.view = Some(v);
                t.csv.validate_at = Some(0.0);
                self.set_message(format!("Modo CSV: {}", dialect_name(&d)));
            }
        }
        self.focus_editor = true;
    }

    fn csv_set_delimiter(&mut self, delim: u8) {
        let mut d = self.tabs[self.active]
            .csv
            .view
            .as_ref()
            .map(|v| v.dialect)
            .unwrap_or_else(|| self.csv_sniff());
        d.delimiter = delim;
        d.decimal_comma = delim != b',';
        self.csv_set_dialect(d);
    }

    /// Shows the active tab in CSV mode with `d`.
    pub(super) fn csv_set_dialect(&mut self, d: CsvDialect) {
        let t = &mut self.tabs[self.active];
        t.csv.decided = true;
        match &mut t.csv.view {
            Some(v) => v.set_dialect(d),
            None => t.csv.view = Some(CsvView::new(d)),
        }
        t.csv.report = None;
        t.csv.validation = None;
        t.csv.problem_lines.clear();
        t.csv.validate_at = Some(0.0);
        self.focus_editor = true;
        self.set_message(format!("Formato: {}", dialect_name(&d)));
    }

    fn csv_open_format(&mut self) {
        let d = view(self).map_or_else(|| self.csv_sniff(), |v| v.dialect);
        self.csv.dialog = Some(CsvDialog::Format {
            delim: if d.delimiter == b'\t' {
                "\\t".into()
            } else {
                (d.delimiter as char).to_string()
            },
            quote: (d.quote as char).to_string(),
            header: d.header,
            save_as: String::new(),
        });
    }

    fn csv_freeze_here(&mut self) {
        let Some(v) = view_mut(self) else { return };
        let (line, col) = (v.cur.line, v.cur.col);
        v.frozen_cols = col.min(4) as u8;
        v.frozen_rows = line.min(4) as u8;
    }

    fn csv_dialect(&self) -> CsvDialect {
        view(self).map_or_else(CsvDialect::default, |v| v.dialect)
    }

    /// Known width (columns) of the active CSV document.
    fn csv_width(&self) -> usize {
        let t = &self.tabs[self.active];
        match t.csv.current_report(t.doc.version()) {
            Some(r) if r.done => r.max_columns.max(1),
            _ => view(self).map_or(0, |v| v.ncols.max(v.names.len())),
        }
    }

    /// Selected columns (or the cursor column).
    fn csv_cols(&self) -> BTreeSet<usize> {
        view(self).map_or_else(BTreeSet::new, |v| v.selected_columns())
    }

    fn csv_key(&mut self, ctx: &Context, key: egui::Key, shift: bool) {
        let i = self.active;
        let t = &mut self.tabs[i];
        let ev = egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: if shift {
                egui::Modifiers::SHIFT
            } else {
                egui::Modifiers::NONE
            },
        };
        let _ = &t.csv;
        ctx.input_mut(|inp| inp.events.push(ev));
        self.focus_editor = true;
    }

    // ------------------------------------------------------------------
    // Jobs
    // ------------------------------------------------------------------

    fn csv_spawn(
        &mut self,
        ctx: &Context,
        label: &str,
        f: impl FnOnce(&Snapshot, &AtomicBool, &AtomicU64) -> Result<Done, CsvError> + Send + 'static,
    ) {
        let t = &mut self.tabs[self.active];
        let snap = t.doc.snapshot();
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicU64::new(0));
        let (tx, rx) = mpsc::channel();
        let (c, p, cx) = (Arc::clone(&cancel), Arc::clone(&progress), ctx.clone());
        let total = snap.len();
        std::thread::spawn(move || {
            let r = f(&snap, &c, &p);
            let _ = tx.send(r);
            cx.request_repaint();
        });
        self.csv.job = Some(CsvJob {
            tab: t.id,
            label: label.to_string(),
            cancel,
            progress,
            total,
            rx,
            then_delete: None,
        });
        self.set_message(format!("{label}…"));
    }

    /// Rewrites the document with `op` (one undo step); `out_d`: the
    /// dialect written (and shown afterwards).
    pub(super) fn csv_run_op(
        &mut self,
        ctx: &Context,
        label: &str,
        op: Box<dyn RowOp>,
        out_d: Option<CsvDialect>,
    ) {
        if let Err(e) = can_rewrite(self) {
            self.set_message(e);
            return;
        }
        let d = self.csv_dialect();
        let eol = self.tabs[self.active].doc.newline();
        let msg = format!("{label}: hecho");
        let mut op = op;
        self.csv_spawn(ctx, label, move |snap, c, p| {
            let od = out_d.unwrap_or(d);
            let plan =
                ops::rewrite_plan(snap, &d, &od, eol.as_bytes(), &mut *op, Some(c), Some(p))?;
            Ok(Done::Plan(plan, msg, out_d))
        });
    }

    fn csv_output(
        &mut self,
        ctx: &Context,
        label: &str,
        what: &'static str,
        out_d: CsvDialect,
        f: impl FnOnce(
                &Snapshot,
                &AtomicBool,
                &AtomicU64,
                &mut dyn std::io::Write,
            ) -> Result<String, CsvError>
            + Send
            + 'static,
    ) {
        if let Err(e) = can_output(self) {
            self.set_message(e);
            return;
        }
        let stem = self.tabs[self.active]
            .doc
            .path()
            .and_then(|p| p.file_stem())
            .map_or_else(|| "datos".to_string(), |s| s.to_string_lossy().into_owned());
        self.csv_spawn(ctx, label, move |snap, c, p| {
            let path = myedit_csv::output_path(
                &stem,
                what,
                if out_d.delimiter == b'\t' {
                    "tsv"
                } else {
                    "csv"
                },
            );
            let file = std::fs::File::create(&path).map_err(CsvError::from)?;
            let mut w = std::io::BufWriter::with_capacity(1 << 20, file);
            let r = f(snap, c, p, &mut w);
            let r = r.and_then(|m| {
                std::io::Write::flush(&mut w)?;
                Ok(m)
            });
            drop(w);
            match r {
                Ok(m) => Ok(Done::Output(path, m, out_d)),
                Err(e) => {
                    let _ = std::fs::remove_file(&path);
                    Err(e)
                }
            }
        });
    }

    /// Polls the CSV job, validation and the automatic mode (every frame).
    pub(super) fn csv_frame(&mut self, ctx: &Context) {
        let now = ctx.input(|i| i.time);
        let auto = self.settings.csv.auto_mode;
        for t in &mut self.tabs {
            let ready = matches!(
                t.doc.load_state(),
                LoadState::Ready | LoadState::Indexing { .. }
            );
            if !t.csv.decided && ready {
                t.csv.decided = true;
                let ext = t
                    .doc
                    .path()
                    .and_then(|p| p.extension())
                    .map(|e| e.to_string_lossy().to_ascii_lowercase())
                    .unwrap_or_default();
                if auto
                    && matches!(ext.as_str(), "csv" | "tsv" | "tab" | "psv")
                    && t.view.hex.is_none()
                {
                    let len = t.doc.byte_len();
                    let head = t.doc.bytes(0..len.min(myedit_json::SNIFF_BYTES));
                    if let Some(d) = myedit_json::sniff_csv(t.doc.path(), &head, len) {
                        t.csv.view = Some(CsvView::new(d));
                        t.csv.validate_at = Some(now);
                    }
                }
            }
            let Some(v) = &t.csv.view else {
                t.csv.validation = None;
                continue;
            };
            let version = t.doc.version();
            // Finished validation.
            if let Some(job) = &t.csv.validation {
                if job.is_done() {
                    let rep = job.report();
                    let jv = job.version;
                    t.csv.validation = None;
                    if jv == version && !rep.cancelled {
                        t.csv.problem_lines = rep
                            .problems
                            .iter()
                            .take(LIST_PROBLEMS)
                            .filter_map(|p| t.doc.line_of_offset(p.offset))
                            .collect();
                        t.csv.report = Some((jv, Arc::new(rep)));
                    }
                } else if job.version != version {
                    job.cancel();
                    t.csv.validation = None;
                    t.csv.validate_at = Some(now + VALIDATE_DELAY);
                } else {
                    ctx.request_repaint_after(std::time::Duration::from_millis(200));
                }
            }
            let stale = t.csv.report.as_ref().is_none_or(|(rv, _)| *rv != version);
            if stale && t.csv.validation.is_none() {
                let at = *t.csv.validate_at.get_or_insert(now + VALIDATE_DELAY);
                if now >= at && matches!(t.doc.load_state(), LoadState::Ready) {
                    t.csv.validate_at = None;
                    let c = ctx.clone();
                    t.csv.validation = Some(ValidationJob::spawn(
                        t.doc.snapshot(),
                        v.dialect,
                        move || c.request_repaint(),
                    ));
                } else {
                    ctx.request_repaint_after(std::time::Duration::from_secs_f64(
                        (at - now).max(0.05),
                    ));
                }
            }
        }
        self.csv_poll_job(ctx);
    }

    fn csv_poll_job(&mut self, ctx: &Context) {
        let Some(job) = &self.csv.job else { return };
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
        let Ok(res) = job.rx.try_recv() else { return };
        let job = self.csv.job.take().expect("checked");
        let Some(idx) = self.tab_index(job.tab) else {
            return;
        };
        match res {
            Err(e) => self.set_message(format!("{}: {e}", job.label)),
            Ok(Done::Plan(plan, msg, new_d)) => {
                let t = &mut self.tabs[idx];
                t.doc.break_undo_coalescing();
                match t.doc.apply_replace_plan(plan) {
                    Ok(_) => {
                        if let (Some(d), Some(v)) = (new_d, &mut t.csv.view) {
                            v.set_dialect(d);
                        }
                        t.matches.clear();
                        t.mark_results_stale();
                        if let Some(v) = &mut t.csv.view {
                            v.sel_cols.clear();
                        }
                        self.set_message(msg);
                        self.editor_output(EditorOutput {
                            edited: true,
                            ..Default::default()
                        });
                    }
                    Err(myedit_core::EditError::Stale) => self.set_message(format!(
                        "{}: el documento cambió mientras se calculaba; vuelve a intentarlo",
                        job.label
                    )),
                    Err(e) => self.set_message(crate::editor::edit_error_text(e)),
                }
            }
            Ok(Done::Output(path, msg, d)) => {
                let size = std::fs::metadata(&path).map_or(0, |m| m.len());
                if size <= INLINE_OUTPUT {
                    let text = std::fs::read_to_string(&path).unwrap_or_default();
                    let _ = std::fs::remove_file(&path);
                    self.new_tab_with(&text);
                } else {
                    self.open_path(path);
                }
                let t = &mut self.tabs[self.active];
                t.csv.decided = true;
                t.csv.view = Some(CsvView::new(CsvDialect { header: true, ..d }));
                t.csv.validate_at = Some(ctx.input(|i| i.time));
                self.set_message(msg);
            }
            Ok(Done::Clipboard(text, msg)) => {
                ctx.copy_text(text);
                self.set_message(msg);
                if let Some(cols) = job.then_delete {
                    self.active = idx;
                    let w = self.csv_width();
                    self.csv_run_op(
                        ctx,
                        "Cortar columnas",
                        Box::new(ops::Permute::delete(&cols, w)),
                        None,
                    );
                }
            }
        }
    }

    /// Status text of the grid (instead of line and column).
    pub(super) fn csv_status(&self) -> Option<String> {
        let t = &self.tabs[self.active];
        let v = t.csv.view.as_ref()?;
        let mut s = format!(
            "Ln {} · Col {} «{}» · {}",
            crate::format::num(v.cur.line + 1),
            v.cur.col + 1,
            v.name(v.cur.col),
            dialect_name(&v.dialect)
        );
        if !v.sel_cols.is_empty() {
            s += &format!(" · {} columnas seleccionadas", v.sel_cols.len());
        }
        if let Some(j) = &t.csv.validation {
            s += &format!(" · comprobando {:.0} %", j.progress() * 100.0);
        } else if let Some(r) = t.csv.current_report(t.doc.version()) {
            if r.total > 0 {
                s += &format!(" · {} problemas", crate::format::num(r.total));
            }
        }
        Some(s)
    }

    // ------------------------------------------------------------------
    // Grid integration
    // ------------------------------------------------------------------

    /// Before the shortcut dispatcher: F2 in a focused grid edits the cell
    /// (as in EmEditor) instead of going to the next bookmark.
    pub(super) fn csv_pre_dispatch(&mut self, ctx: &Context) {
        let i = self.active;
        if self.tabs[i].csv.view.is_none() || !Self::view_focused(ctx) {
            return;
        }
        let mut hit = false;
        ctx.input_mut(|inp| {
            inp.events.retain(|e| {
                let f2 = matches!(e, egui::Event::Key { key: egui::Key::F2, pressed: true, modifiers, .. } if modifiers.is_none());
                hit |= f2;
                !f2
            })
        });
        if hit {
            self.csv_edit_cell_dialog_or_inline();
        }
    }

    fn csv_edit_cell_dialog_or_inline(&mut self) {
        let t = &mut self.tabs[self.active];
        if let Some(v) = &mut t.csv.view {
            if v.current_value(&t.doc).contains(['\n', '\r']) {
                self.csv_edit_cell_dialog();
            } else {
                v.pending_edit = true;
            }
        }
    }

    fn csv_edit_cell_dialog(&mut self) {
        let t = &self.tabs[self.active];
        if let Some(v) = &t.csv.view {
            self.csv.dialog = Some(CsvDialog::EditCell {
                pos: v.cur,
                text: v.current_value(&t.doc),
            });
        }
    }

    /// Draws the grid of tab `idx` (views.rs) and converts its output.
    pub(super) fn csv_grid(
        &mut self,
        ui: &mut Ui,
        idx: usize,
        cfg_base: (f32, bool, bool, u8, bool),
        read_only: Option<&str>,
    ) -> Option<EditorOutput> {
        let (font_size, request_focus, interactive, pane, passive) = cfg_base;
        let t = &mut self.tabs[idx];
        let version = t.doc.version();
        let id = t.id;
        let report = t
            .csv
            .report
            .as_ref()
            .filter(|(v, _)| *v == version)
            .map(|(_, r)| Arc::clone(r));
        let v = t.csv.view.as_mut()?;
        let cfg = CsvConfig {
            font_size,
            request_focus,
            interactive,
            read_only,
            pane,
            passive,
            report: report.as_deref(),
            problem_lines: &t.csv.problem_lines,
        };
        let o: CsvOutput = v.show(ui, &mut t.doc, &cfg);
        if o.edited {
            t.matches.clear();
            t.mark_results_stale();
        }
        if o.selection_changed {
            self.csv.sel_changed = Some(id);
        }
        self.csv
            .actions
            .extend(o.actions.into_iter().map(|a| (id, a)));
        Some(EditorOutput {
            message: o.message,
            edited: o.edited,
            activated: o.activated,
            ..EditorOutput::default()
        })
    }

    /// After the central area: grid actions, selection mirroring, pasted
    /// columns.
    pub(super) fn csv_after_frame(&mut self, ctx: &Context) {
        if let Some(id) = self.csv.sel_changed.take() {
            if let Some(i) = self.tab_index(id) {
                let t = &mut self.tabs[i];
                let version = t.doc.version();
                if let Some(v) = &t.csv.view {
                    let rep = t.csv.current_report(version);
                    let (ranges, primary, _) = v.selection_ranges(&t.doc, rep);
                    if !ranges.is_empty() {
                        t.ed.set_selection_ranges(&mut t.doc, &ranges, primary);
                    }
                }
            }
        }
        let actions = std::mem::take(&mut self.csv.actions);
        for (id, a) in actions {
            if self.tabs[self.active].id != id {
                continue;
            }
            match a {
                CsvAction::Command(c) => {
                    let _ = self.run_command(ctx, c);
                }
                CsvAction::ColumnClicked(_) => self.csv_prefill(true, false),
                CsvAction::EditCellDialog => self.csv_edit_cell_dialog(),
            }
        }
    }

    /// Pre-fills the filter bar (`filter`) or the Datos panel with the
    /// current column; `open` opens them (with the current value as the
    /// condition), otherwise only an open one follows the column.
    pub(super) fn csv_prefill(&mut self, filter: bool, open: bool) {
        let t = &self.tabs[self.active];
        let Some(v) = &t.csv.view else { return };
        let col = v.cur.col;
        let value = open.then(|| v.current_value(&t.doc));
        let (d, name, id) = (v.dialect, v.name(col), t.id);
        if filter || !open {
            self.prefill_filter_column(col, value.clone().filter(|_| filter), open && filter);
        }
        if !filter || !open {
            let name = if d.header {
                name
            } else {
                format!("col{}", col + 1)
            };
            self.json
                .csv_column(id, d, name, value.filter(|_| !filter), open && !filter);
        }
    }

    /// A paste event while "Pegar columnas" is armed.
    pub(super) fn csv_take_paste(&mut self, ctx: &Context) {
        if !self.csv_paste_columns_armed {
            return;
        }
        let text = ctx.input_mut(|inp| {
            let mut t = None;
            inp.events.retain(|e| match e {
                egui::Event::Paste(s) if t.is_none() => {
                    t = Some(s.clone());
                    false
                }
                _ => true,
            });
            t
        });
        let Some(text) = text else { return };
        self.csv_paste_columns_armed = false;
        let d = self.csv_dialect();
        let pd = if text.contains('\t') {
            CsvDialect {
                delimiter: b'\t',
                ..d
            }
        } else {
            d
        };
        let mut rows = myedit_csv::record::parse_text(&text, &pd);
        let at = view(self).map_or(0, |v| v.cur.col);
        let names = if d.header && !rows.is_empty() {
            Some(rows.remove(0))
        } else {
            None
        };
        let n = rows.len();
        self.csv_run_op(
            ctx,
            "Pegar columnas",
            Box::new(ops::PasteColumns::new(at, rows, names)),
            None,
        );
        self.set_message(format!("Pegando columnas ({n} filas)…"));
    }

    // ------------------------------------------------------------------
    // Commands
    // ------------------------------------------------------------------

    fn csv_clear_cells(&mut self) {
        let t = &mut self.tabs[self.active];
        let Some(v) = &t.csv.view else { return };
        match v.clear_cells(&mut t.doc) {
            Ok(true) => self.editor_output(EditorOutput {
                edited: true,
                ..Default::default()
            }),
            Ok(false) => {}
            Err(e) => self.set_message(e),
        }
    }

    fn csv_insert(&mut self, ctx: &Context, right: bool) {
        let w = self.csv_width();
        let cols = self.csv_cols();
        let at = if right {
            cols.iter().next_back().map_or(0, |c| c + 1)
        } else {
            cols.iter().next().copied().unwrap_or(0)
        };
        self.csv_run_op(
            ctx,
            "Insertar columna",
            Box::new(ops::Permute::insert(at, "Nueva", "", w)),
            None,
        );
        if let Some(v) = view_mut(self) {
            v.goto(
                CellPos {
                    line: v.cur.line,
                    col: at,
                },
                false,
            );
        }
    }

    fn csv_shift(&mut self, ctx: &Context, dir: i32) {
        let (cols, w) = (self.csv_cols(), self.csv_width());
        match ops::Permute::shift(&cols, dir, w) {
            Some(p) => {
                self.csv_run_op(ctx, "Mover columnas", Box::new(p), None);
                if let Some(v) = view_mut(self) {
                    let moved: BTreeSet<usize> = cols
                        .iter()
                        .map(|&c| (c as i64 + dir as i64).max(0) as usize)
                        .collect();
                    v.select_columns(moved);
                }
            }
            None => self.set_message("Las columnas ya están en el borde"),
        }
    }

    fn csv_map(&mut self, ctx: &Context, label: &str, f: ops::CellFn) {
        let d = self.csv_dialect();
        let cols = self.csv_cols();
        self.csv_run_op(
            ctx,
            label,
            Box::new(ops::MapCells {
                cols: Some(cols),
                header: false,
                f,
                dialect: d,
            }),
            None,
        );
    }

    fn csv_delete_empty(&mut self, ctx: &Context) {
        if let Err(e) = can_rewrite(self) {
            self.set_message(e);
            return;
        }
        let d = self.csv_dialect();
        let eol = self.tabs[self.active].doc.newline();
        self.csv_spawn(ctx, "Eliminar columnas vacías", move |snap, c, p| {
            let (max, _, empty) = ops::column_survey(snap, &d, Some(c))?;
            if empty.is_empty() {
                return Err(CsvError::new("No hay columnas vacías"));
            }
            let n = empty.len();
            let mut op = ops::Permute::delete(&empty, max);
            let plan = ops::rewrite_plan(snap, &d, &d, eol.as_bytes(), &mut op, Some(c), Some(p))?;
            Ok(Done::Plan(
                plan,
                format!("{n} columnas vacías eliminadas"),
                None,
            ))
        });
    }

    fn csv_same_columns(&mut self, ctx: &Context) {
        if let Err(e) = can_rewrite(self) {
            self.set_message(e);
            return;
        }
        let d = self.csv_dialect();
        let eol = self.tabs[self.active].doc.newline();
        self.csv_spawn(ctx, "Igualar el número de columnas", move |snap, c, p| {
            let (max, _, _) = ops::column_survey(snap, &d, Some(c))?;
            let mut op = ops::PadColumns { width: max };
            let plan = ops::rewrite_plan(snap, &d, &d, eol.as_bytes(), &mut op, Some(c), Some(p))?;
            Ok(Done::Plan(
                plan,
                format!("Todas las filas tienen {max} columnas"),
                None,
            ))
        });
    }

    fn csv_align(&mut self, ctx: &Context, right: bool) {
        if let Err(e) = can_rewrite(self) {
            self.set_message(e);
            return;
        }
        let d = self.csv_dialect();
        let eol = self.tabs[self.active].doc.newline();
        self.csv_spawn(ctx, "Alinear columnas", move |snap, c, p| {
            let widths = ops::column_widths(snap, &d, true, 200, Some(c), None)?;
            let mut op = ops::Align {
                widths,
                right,
                dialect: d,
            };
            let plan = ops::rewrite_plan(snap, &d, &d, eol.as_bytes(), &mut op, Some(c), Some(p))?;
            Ok(Done::Plan(
                plan,
                "Columnas alineadas (Quitar la alineación lo deshace)".into(),
                None,
            ))
        });
    }

    fn csv_transpose(&mut self, ctx: &Context) {
        if let Err(e) = can_rewrite(self) {
            self.set_message(e);
            return;
        }
        let d = self.csv_dialect();
        let eol = self.tabs[self.active].doc.newline();
        self.csv_spawn(ctx, "Transponer", move |snap, _, _| {
            let text = ops::transpose_text(snap, &d, eol)?;
            let plan = snap.plan_replace_stream(0..snap.len(), |emit| {
                emit(text.as_bytes());
                Ok(())
            })?;
            Ok(Done::Plan(plan, "Transpuesto".into(), None))
        });
    }

    fn csv_quick_sort(&mut self, ctx: &Context, desc: bool) {
        let t = &self.tabs[self.active];
        let Some(v) = &t.csv.view else { return };
        let col = v.cur.col;
        // Numbers sort as numbers when the column looks numeric.
        let rows = read_rows(&t.doc, if v.dialect.header { 1 } else { 0 }, 50, &v.dialect);
        let vals: Vec<String> = rows
            .iter()
            .map(|r| r.value(col, &v.dialect))
            .filter(|s| !s.trim().is_empty())
            .collect();
        let numeric = !vals.is_empty()
            && vals
                .iter()
                .all(|s| myedit_csv::values::parse_number(s, v.dialect.decimal_comma).is_some());
        let ty = if numeric {
            KeyType::Number
        } else {
            KeyType::Natural
        };
        self.csv_sort(
            ctx,
            SortSpec {
                keys: vec![SortKeySpec { col, ty, desc }],
                unique: false,
            },
        );
    }

    pub(super) fn csv_sort(&mut self, ctx: &Context, spec: SortSpec) {
        if let Err(e) = can_rewrite(self) {
            self.set_message(e);
            return;
        }
        let d = self.csv_dialect();
        self.csv_spawn(ctx, "Ordenar", move |snap, c, p| {
            let plan = myedit_csv::sort::sort_plan(
                snap,
                &d,
                &spec,
                SortConfig::default(),
                Some(c),
                Some(p),
            )?;
            Ok(Done::Plan(plan, "Ordenado".into(), None))
        });
    }

    pub(super) fn csv_dedupe(&mut self, ctx: &Context, cols: Vec<usize>, ignore_case: bool) {
        if let Err(e) = can_rewrite(self) {
            self.set_message(e);
            return;
        }
        let d = self.csv_dialect();
        let eol = self.tabs[self.active].doc.newline();
        self.csv_spawn(ctx, "Quitar duplicadas", move |snap, c, p| {
            let (plan, n) = myedit_csv::sort::dedupe_plan(
                snap,
                &d,
                &cols,
                ignore_case,
                eol.as_bytes(),
                SortConfig::default(),
                Some(c),
                Some(p),
            )?;
            Ok(Done::Plan(
                plan,
                format!("{n} filas duplicadas eliminadas"),
                None,
            ))
        });
    }

    /// "Ordenar columnas": reorders the columns by their names (natural
    /// order, ignoring case).
    fn csv_sort_columns(&mut self, ctx: &Context, desc: bool) {
        let w = self.csv_width();
        let Some(v) = view(self) else { return };
        let names: Vec<String> = (0..w).map(|c| v.name(c).to_lowercase()).collect();
        let mut order: Vec<usize> = (0..w).collect();
        order.sort_by(|&a, &b| {
            let o = myedit_core::transform::sort::natural_cmp(&names[a], &names[b], true);
            if desc {
                o.reverse()
            } else {
                o
            }
        });
        let p = ops::Permute {
            map: order.into_iter().map(ops::Src::Col).collect(),
            rest: Some(w),
        };
        self.csv_run_op(ctx, "Ordenar las columnas", Box::new(p), None);
    }

    fn csv_extract(&mut self, ctx: &Context) {
        let d = self.csv_dialect();
        let cols: Vec<usize> = self.csv_cols().into_iter().collect();
        self.csv_output(
            ctx,
            "Extraer columnas",
            "columnas",
            d,
            move |snap, c, p, w| {
                let mut op = ops::Permute::extract(&cols);
                let mut err = None;
                ops::drive(snap, &d, &d, b"\r\n", &mut op, Some(c), Some(p), &mut |b| {
                    if err.is_none() {
                        if let Err(e) = w.write_all(b) {
                            err = Some(e);
                        }
                    }
                })?;
                if let Some(e) = err {
                    return Err(e.into());
                }
                Ok(format!(
                    "{} columnas extraídas a un documento nuevo",
                    cols.len()
                ))
            },
        );
    }

    fn csv_copy_columns(&mut self, ctx: &Context, cut: bool) {
        let d = self.csv_dialect();
        let cols: Vec<usize> = self.csv_cols().into_iter().collect();
        let set: BTreeSet<usize> = cols.iter().copied().collect();
        if let Err(e) = if cut {
            can_rewrite(self)
        } else {
            can_output(self)
        } {
            self.set_message(e);
            return;
        }
        self.csv_spawn(ctx, if cut { "Cortar columnas" } else { "Copiar columnas" }, move |snap, c, p| {
            let mut op = ops::Permute::extract(&cols);
            let mut out = Vec::new();
            let mut too_big = false;
            ops::drive(snap, &d, &d, b"\r\n", &mut op, Some(c), Some(p), &mut |b| {
                if out.len() + b.len() > crate::editor::COPY_WARN_BYTES as usize {
                    too_big = true;
                    c.store(true, Ordering::Relaxed);
                } else {
                    out.extend_from_slice(b);
                }
            })
            .or_else(|e| if too_big { Ok(0) } else { Err(e) })?;
            if too_big {
                return Err(CsvError::new("Las columnas ocupan demasiado para el portapapeles (usa «Extraer columnas»)"));
            }
            let n = cols.len();
            Ok(Done::Clipboard(String::from_utf8_lossy(&out).into_owned(), format!("{n} columnas copiadas")))
        });
        if cut {
            if let Some(j) = &mut self.csv.job {
                j.then_delete = Some(set);
            }
        }
    }

    fn csv_flash_fill(&mut self, ctx: &Context) {
        let t = &self.tabs[self.active];
        let Some(v) = &t.csv.view else { return };
        let d = v.dialect;
        let col = v.cur.col;
        let rows = read_rows(&t.doc, 0, 2000, &d);
        let mut examples = Vec::new();
        let mut empty = 0;
        for r in rows.iter().filter(|r| !(d.header && r.line == 0)) {
            let vals: Vec<String> = (0..r.spans.len()).map(|c| r.value(c, &d)).collect();
            let target = vals.get(col).cloned().unwrap_or_default();
            if target.is_empty() {
                empty += 1;
            } else if examples.len() < 8 {
                examples.push(myedit_csv::flashfill::Example {
                    inputs: vals,
                    output: target,
                });
            }
        }
        if examples.is_empty() {
            self.set_message(
                "Flash Fill: escribe primero el valor deseado en algunas celdas de la columna",
            );
            return;
        }
        if empty == 0 && rows.len() >= 2000 {
            // Many filled rows at the start: still fill the rest.
        }
        let Some(program) = myedit_csv::flashfill::learn(&examples, col) else {
            self.set_message(
                "Flash Fill: no se encontró un patrón; escribe más ejemplos o revísalos",
            );
            return;
        };
        let names: Vec<String> = (0..v.ncols).map(|c| v.name(c)).collect();
        let desc = program.describe(&names);
        self.csv_run_op(
            ctx,
            "Flash Fill",
            Box::new(ops::FlashFillOp {
                col,
                program,
                dialect: d,
                only_empty: true,
            }),
            None,
        );
        self.set_message(format!("Flash Fill: {desc}"));
    }

    fn csv_statistics(&mut self, ctx: &Context) {
        let d = self.csv_dialect();
        let out_d = CsvDialect { header: true, ..d };
        self.csv_output(
            ctx,
            "Estadísticas",
            "estadisticas",
            out_d,
            move |snap, c, p, w| {
                let stats = myedit_csv::analyze::column_stats(snap, &d, Some(c), Some(p))?;
                myedit_csv::analyze::write_stats(&stats, &out_d, w)?;
                Ok(format!("Estadísticas de {} columnas", stats.len()))
            },
        );
    }

    fn csv_open_from_fixed(&mut self) {
        let t = &self.tabs[self.active];
        let lines: Vec<String> = (0..200u64)
            .filter_map(|l| t.doc.line(l).map(|s| s.into_owned()))
            .collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let cuts = ops::detect_fixed_cuts(&refs);
        self.csv.dialog = Some(CsvDialog::FromFixed {
            cuts: cuts
                .iter()
                .map(|c| c.to_string())
                .collect::<Vec<_>>()
                .join(", "),
            target: 0,
        });
    }

    fn csv_next_problem(&mut self) {
        let t = &mut self.tabs[self.active];
        let cur = t.csv.view.as_ref().map_or(0, |v| v.cur.line);
        let next = t
            .csv
            .problem_lines
            .range(cur + 1..)
            .next()
            .or_else(|| t.csv.problem_lines.iter().next())
            .copied();
        match next {
            Some(l) => self.csv_goto_line(l),
            None => self.set_message("No hay problemas CSV"),
        }
    }

    fn csv_goto_line(&mut self, line: u64) {
        let t = &mut self.tabs[self.active];
        let version = t.doc.version();
        let rep = t.csv.current_report(version).cloned();
        if let Some(v) = &mut t.csv.view {
            let l = crate::csvgrid::record_start_line(&t.doc, line, &v.dialect, rep.as_ref());
            v.goto(
                CellPos {
                    line: l,
                    col: v.cur.col,
                },
                false,
            );
        } else if let Some(o) = t.doc.offset_of_line(line) {
            t.ed.set_caret(&mut t.doc, o, false);
        }
        self.csv.sel_changed = Some(t.id);
        self.focus_editor = true;
    }

    // ------------------------------------------------------------------
    // Problems panel
    // ------------------------------------------------------------------

    pub(super) fn csv_problems_shown(&self) -> bool {
        self.csv.problems_open && self.tabs[self.active].csv.view.is_some()
    }

    pub(super) fn csv_problems_panel(&mut self, ui: &mut Ui) {
        let t = &self.tabs[self.active];
        let version = t.doc.version();
        let mut goto = None;
        let mut close = false;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Problemas CSV").strong());
            match (&t.csv.validation, t.csv.current_report(version)) {
                (Some(j), _) => {
                    ui.add(egui::Spinner::new());
                    ui.label(format!("Comprobando… {:.0} %", j.progress() * 100.0));
                }
                (None, Some(r)) => {
                    ui.label(format!(
                        "{} registros · {} columnas esperadas · {} problemas{}",
                        crate::format::num(r.records),
                        r.expected,
                        crate::format::num(r.total),
                        if r.problems.len() < r.total as usize {
                            format!(
                                " (se muestran {})",
                                crate::format::num(r.problems.len() as u64)
                            )
                        } else {
                            String::new()
                        }
                    ));
                }
                (None, None) => {
                    ui.label("Pendiente de comprobar (tras editar se vuelve a comprobar)");
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("×").on_hover_text("Cerrar").clicked() {
                    close = true;
                }
            });
        });
        if let Some(r) = t.csv.current_report(version) {
            let row_h = ui.text_style_height(&egui::TextStyle::Body);
            let n = r.problems.len().min(LIST_PROBLEMS);
            ScrollArea::vertical()
                .auto_shrink([false, false])
                .show_rows(ui, row_h, n, |ui, range| {
                    for p in &r.problems[range] {
                        let line = t.doc.line_of_offset(p.offset).unwrap_or(0);
                        let label = format!(
                            "Línea {} (registro {}): {}",
                            crate::format::num(line + 1),
                            crate::format::num(p.record + 1),
                            p.kind.describe()
                        );
                        if ui.selectable_label(false, label).clicked() {
                            goto = Some(line);
                        }
                    }
                });
        }
        if close {
            self.csv.problems_open = false;
        }
        if let Some(l) = goto {
            self.csv_goto_line(l);
        }
    }

    // ------------------------------------------------------------------
    // Dialogs
    // ------------------------------------------------------------------

    pub(super) fn csv_dialog_open(&self) -> bool {
        self.csv.dialog.is_some()
    }

    pub(super) fn csv_dialogs(&mut self, ctx: &Context) {
        let Some(mut dlg) = self.csv.dialog.take() else {
            return;
        };
        let names: Vec<String> = view(self).map_or_else(Vec::new, |v| {
            (0..self.csv_width().max(v.ncols).max(1))
                .map(|c| format!("{} · {}", c + 1, v.name(c)))
                .collect()
        });
        let mut ok = false;
        let mut cancel = false;
        let title = match &dlg {
            CsvDialog::Format { .. } => "Formato CSV definido por el usuario",
            CsvDialog::Combine { .. } => "Combinar columnas",
            CsvDialog::Split { .. } => "Dividir columna",
            CsvDialog::Fill { .. } => "Rellenar columna",
            CsvDialog::Sort { .. } => "Ordenación avanzada",
            CsvDialog::Dedupe { .. } => "Quitar filas duplicadas",
            CsvDialog::Convert { .. } => "Convertir a otro formato",
            CsvDialog::FromFixed { .. } => "Columnas de ancho fijo a CSV",
            CsvDialog::Pivot { .. } => "Tabla dinámica",
            CsvDialog::Unpivot { .. } => "Anular dinamización (Unpivot)",
            CsvDialog::Join { .. } => "Combinar con otro CSV (Join)",
            CsvDialog::AddHeader { .. } => "Añadir fila de cabecera",
            CsvDialog::CombineLines { .. } => "Combinar líneas con la misma clave",
            CsvDialog::MoveCopy { .. } => "Mover o copiar columnas",
            CsvDialog::EditCell { .. } => "Editar celda",
        };
        let others: Vec<(u64, String)> = self
            .tabs
            .iter()
            .filter(|t| t.id != self.tabs[self.active].id)
            .map(|t| (t.id, t.title()))
            .collect();
        let other_names: Vec<String> = match &dlg {
            CsvDialog::Join { other: Some(o), .. } => self
                .tab_index(*o)
                .map(|i| {
                    let t = &self.tabs[i];
                    let len = t.doc.byte_len();
                    let head = t.doc.bytes(0..len.min(myedit_json::SNIFF_BYTES));
                    let d = t
                        .csv
                        .view
                        .as_ref()
                        .map(|v| v.dialect)
                        .or_else(|| myedit_json::sniff_csv(t.doc.path(), &head, len))
                        .unwrap_or_default();
                    let first = read_rows(&t.doc, 0, 1, &d);
                    first.first().map_or_else(Vec::new, |r| {
                        (0..r.spans.len())
                            .map(|c| {
                                if d.header {
                                    format!("{} · {}", c + 1, r.value(c, &d))
                                } else {
                                    format!("{} · Columna {}", c + 1, c + 1)
                                }
                            })
                            .collect()
                    })
                })
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        egui::Window::new(title)
            .collapsible(false)
            .resizable(true)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                match &mut dlg {
                    CsvDialog::Format { delim, quote, header, save_as } => {
                        ui.horizontal(|ui| {
                            ui.label("Separador (un carácter; \\t = tabulador):");
                            ui.add(TextEdit::singleline(delim).desired_width(40.0));
                        });
                        ui.horizontal(|ui| {
                            ui.label("Comillas:");
                            ui.add(TextEdit::singleline(quote).desired_width(40.0));
                        });
                        ui.checkbox(header, "La primera fila es la cabecera");
                        ui.horizontal(|ui| {
                            ui.label("Guardar como formato (nombre, opcional):");
                            ui.text_edit_singleline(save_as);
                        });
                    }
                    CsvDialog::Combine { cols, sep, header, keep } => {
                        ui.label("Columnas a combinar (en orden):");
                        col_checks(ui, "comb", &names, cols);
                        ui.horizontal(|ui| {
                            ui.label("Separador:");
                            ui.text_edit_singleline(sep);
                        });
                        ui.horizontal(|ui| {
                            ui.label("Nombre de la columna nueva (vacío: los nombres unidos):");
                            ui.text_edit_singleline(header);
                        });
                        ui.checkbox(keep, "Conservar las columnas originales");
                    }
                    CsvDialog::Split { col, mode, text, parts, keep, error } => {
                        col_combo(ui, "split-col", &names, col);
                        ui.horizontal(|ui| {
                            ui.radio_value(mode, 0, "Por separador");
                            ui.radio_value(mode, 1, "Por expresión regular");
                            ui.radio_value(mode, 2, "Ancho fijo");
                        });
                        let hint = match mode {
                            0 => "Texto separador",
                            1 => "Expresión regular (con grupos: un grupo por columna)",
                            _ => "Anchos en caracteres, p. ej. 3, 5, 10",
                        };
                        ui.add(TextEdit::singleline(text).hint_text(hint));
                        ui.horizontal(|ui| {
                            ui.label("Número de columnas (0 = las necesarias):");
                            ui.add(egui::DragValue::new(parts).range(0..=256));
                        });
                        ui.checkbox(keep, "Conservar la columna original");
                        if let Some(e) = error {
                            ui.colored_label(ui.visuals().error_fg_color, e.as_str());
                        }
                    }
                    CsvDialog::Fill { col, seq, value, start, step, pad, prefix, suffix, only_empty } => {
                        col_combo(ui, "fill-col", &names, col);
                        ui.horizontal(|ui| {
                            ui.radio_value(seq, false, "Valor");
                            ui.radio_value(seq, true, "Secuencia numérica");
                        });
                        if *seq {
                            egui::Grid::new("fill-seq").show(ui, |ui| {
                                ui.label("Inicio:");
                                ui.text_edit_singleline(start);
                                ui.end_row();
                                ui.label("Incremento:");
                                ui.text_edit_singleline(step);
                                ui.end_row();
                                ui.label("Dígitos (ceros a la izquierda):");
                                ui.add(egui::DragValue::new(pad).range(0..=20));
                                ui.end_row();
                                ui.label("Prefijo:");
                                ui.text_edit_singleline(prefix);
                                ui.end_row();
                                ui.label("Sufijo:");
                                ui.text_edit_singleline(suffix);
                                ui.end_row();
                            });
                        } else {
                            ui.text_edit_singleline(value);
                        }
                        ui.checkbox(only_empty, "Solo las celdas vacías");
                    }
                    CsvDialog::Sort { keys, unique } => {
                        let mut remove = None;
                        for (i, (c, ty, desc)) in keys.iter_mut().enumerate() {
                            ui.horizontal(|ui| {
                                ui.label(format!("Clave {}:", i + 1));
                                col_combo(ui, &format!("sort-col-{i}"), &names, c);
                                egui::ComboBox::from_id_salt(format!("sort-ty-{i}"))
                                    .selected_text(KeyType::ALL[*ty].label())
                                    .show_ui(ui, |ui| {
                                        for (k, t) in KeyType::ALL.iter().enumerate() {
                                            ui.selectable_value(ty, k, t.label());
                                        }
                                    });
                                ui.checkbox(desc, "Descendente");
                                if i > 0 && ui.small_button("Quitar").clicked() {
                                    remove = Some(i);
                                }
                            });
                        }
                        if let Some(i) = remove {
                            keys.remove(i);
                        }
                        if keys.len() < 8 && ui.button("Añadir clave").clicked() {
                            keys.push((0, 0, false));
                        }
                        ui.checkbox(unique, "Conservar solo la primera fila de cada clave");
                        ui.label(RichText::new("La cabecera se queda arriba; las líneas vacías van al final. En archivos enormes se ordena con archivos temporales.").small().weak());
                    }
                    CsvDialog::Dedupe { cols, ignore_case } => {
                        ui.label("Columnas clave (ninguna: la fila completa):");
                        col_checks(ui, "dedupe", &names, cols);
                        ui.checkbox(ignore_case, "Sin distinguir mayúsculas y minúsculas");
                        ui.label(RichText::new("Se conserva la primera fila de cada clave, en su sitio.").small().weak());
                    }
                    CsvDialog::Convert { target, custom, quote_all } => {
                        for (i, l) in ["CSV (coma)", "CSV (punto y coma)", "TSV (tabulador)", "DSV (barra vertical)", "Otro separador", "Columnas de ancho fijo"].iter().enumerate() {
                            ui.radio_value(target, i, *l);
                        }
                        if *target == 4 {
                            ui.add(TextEdit::singleline(custom).desired_width(40.0).hint_text("separador"));
                        }
                        if *target < 5 {
                            ui.checkbox(quote_all, "Entrecomillar todas las celdas");
                        }
                    }
                    CsvDialog::FromFixed { cuts, target } => {
                        ui.label("Posiciones (en caracteres) donde empieza cada columna, detectadas de las primeras líneas:");
                        ui.text_edit_singleline(cuts);
                        for (i, l) in ["CSV (coma)", "CSV (punto y coma)", "TSV (tabulador)"].iter().enumerate() {
                            ui.radio_value(target, i, *l);
                        }
                    }
                    CsvDialog::Pivot { rows, col, value, agg, total } => {
                        ui.label("Filas (agrupar por):");
                        col_checks(ui, "piv-rows", &names, rows);
                        ui.horizontal(|ui| {
                            ui.label("Columnas (valores distintos):");
                            opt_col_combo(ui, "piv-col", &names, col, "(ninguna)");
                        });
                        ui.horizontal(|ui| {
                            ui.label("Valor:");
                            opt_col_combo(ui, "piv-val", &names, value, "(contar filas)");
                        });
                        ui.horizontal(|ui| {
                            ui.label("Cálculo:");
                            egui::ComboBox::from_id_salt("piv-agg").selected_text(Agg::ALL[*agg].label()).show_ui(ui, |ui| {
                                for (k, a) in Agg::ALL.iter().enumerate() {
                                    ui.selectable_value(agg, k, a.label());
                                }
                            });
                        });
                        ui.checkbox(total, "Columna de total");
                        ui.label(RichText::new("El resultado se abre en un documento nuevo. Sirve para archivos de varios GB (ordenación externa).").small().weak());
                    }
                    CsvDialog::Unpivot { ids, values, attr, value, skip_empty } => {
                        ui.label("Columnas que se repiten en cada fila (identificadores):");
                        col_checks(ui, "unp-ids", &names, ids);
                        ui.label("Columnas que pasan a filas (ninguna: todas las demás):");
                        col_checks(ui, "unp-vals", &names, values);
                        ui.horizontal(|ui| {
                            ui.label("Nombre de la columna de atributos:");
                            ui.text_edit_singleline(attr);
                        });
                        ui.horizontal(|ui| {
                            ui.label("Nombre de la columna de valores:");
                            ui.text_edit_singleline(value);
                        });
                        ui.checkbox(skip_empty, "Omitir valores vacíos");
                    }
                    CsvDialog::Join { other, keys, kind, ignore_case } => {
                        ui.horizontal(|ui| {
                            ui.label("Otro documento (abierto en una pestaña):");
                            let sel = other.and_then(|o| others.iter().find(|x| x.0 == o)).map_or("(elige)".to_string(), |x| x.1.clone());
                            egui::ComboBox::from_id_salt("join-other").selected_text(sel).show_ui(ui, |ui| {
                                for (id, t) in &others {
                                    ui.selectable_value(other, Some(*id), t);
                                }
                            });
                        });
                        let mut remove = None;
                        for (i, (l, r)) in keys.iter_mut().enumerate() {
                            ui.horizontal(|ui| {
                                ui.label("Clave:");
                                col_combo(ui, &format!("join-l{i}"), &names, l);
                                ui.label("=");
                                col_combo(ui, &format!("join-r{i}"), &other_names, r);
                                if i > 0 && ui.small_button("Quitar").clicked() {
                                    remove = Some(i);
                                }
                            });
                        }
                        if let Some(i) = remove {
                            keys.remove(i);
                        }
                        if ui.button("Añadir clave").clicked() {
                            keys.push((0, 0));
                        }
                        for (i, k) in JoinKind::ALL.iter().enumerate() {
                            ui.radio_value(kind, i, k.label());
                        }
                        ui.checkbox(ignore_case, "Sin distinguir mayúsculas y minúsculas");
                        ui.label(RichText::new("El resultado (ordenado por la clave) se abre en un documento nuevo. Usa ordenación externa: sirve para archivos de varios GB.").small().weak());
                    }
                    CsvDialog::AddHeader { names: n } => {
                        ui.label("Nombres de las columnas (separados por el separador del documento):");
                        ui.text_edit_singleline(n);
                    }
                    CsvDialog::CombineLines { keys, sep } => {
                        ui.label("Columnas clave: las filas seguidas con la misma clave se unen");
                        col_checks(ui, "cl-keys", &names, keys);
                        ui.horizontal(|ui| {
                            ui.label("Separador de los valores unidos:");
                            ui.text_edit_singleline(sep);
                        });
                    }
                    CsvDialog::MoveCopy { to, copy } => {
                        ui.label("Delante de la columna:");
                        let mut with_end = names.clone();
                        with_end.push("(al final)".into());
                        col_combo(ui, "mc-to", &with_end, to);
                        ui.checkbox(copy, "Copiar (conservar las originales)");
                    }
                    CsvDialog::EditCell { text, .. } => {
                        ui.add(TextEdit::multiline(text).desired_rows(6).desired_width(420.0).font(egui::TextStyle::Monospace));
                        ui.label(RichText::new("Se entrecomilla automáticamente si contiene el separador, comillas o saltos de línea.").small().weak());
                    }
                }
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Aceptar").clicked() {
                        ok = true;
                    }
                    if ui.button("Cancelar").clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        cancel = true;
                    }
                });
            });
        if cancel {
            self.focus_editor = true;
            return;
        }
        if !ok {
            self.csv.dialog = Some(dlg);
            return;
        }
        if let Some(back) = self.csv_accept(ctx, dlg) {
            self.csv.dialog = Some(back);
        } else {
            self.focus_editor = true;
        }
    }

    /// Runs an accepted dialog; returns it back when its input is wrong.
    fn csv_accept(&mut self, ctx: &Context, dlg: CsvDialog) -> Option<CsvDialog> {
        let d = self.csv_dialect();
        let w = self.csv_width();
        match dlg {
            CsvDialog::Format {
                delim,
                quote,
                header,
                save_as,
            } => {
                let f = UserFormat {
                    name: save_as.trim().to_string(),
                    delimiter: delim.clone(),
                    quote: quote.clone(),
                    header,
                };
                let Some(nd) = f.dialect() else {
                    self.set_message("El separador y las comillas deben ser un solo carácter");
                    return Some(CsvDialog::Format {
                        delim,
                        quote,
                        header,
                        save_as,
                    });
                };
                if !f.name.is_empty() {
                    self.settings.csv.formats.retain(|x| x.name != f.name);
                    self.settings.csv.formats.push(f);
                    self.settings.save();
                }
                self.csv_set_dialect(nd);
            }
            CsvDialog::Combine {
                cols,
                sep,
                header,
                keep,
            } => {
                if cols.len() < 2 {
                    self.set_message("Elige al menos dos columnas");
                    return Some(CsvDialog::Combine {
                        cols,
                        sep,
                        header,
                        keep,
                    });
                }
                let header = (!header.trim().is_empty()).then_some(header);
                self.csv_run_op(
                    ctx,
                    "Combinar columnas",
                    Box::new(ops::Combine {
                        cols: cols.into_iter().collect(),
                        sep,
                        header,
                        keep,
                        dialect: d,
                    }),
                    None,
                );
            }
            CsvDialog::Split {
                col,
                mode,
                text,
                parts,
                keep,
                ..
            } => {
                let m = match mode {
                    0 => SplitMode::Delimiter(text.clone()),
                    1 => match regex::Regex::new(&text) {
                        Ok(r) => SplitMode::Regex(r),
                        Err(e) => {
                            return Some(CsvDialog::Split {
                                col,
                                mode,
                                text,
                                parts,
                                keep,
                                error: Some(format!("Expresión no válida: {e}")),
                            });
                        }
                    },
                    _ => {
                        let ws: Option<Vec<usize>> = text
                            .split([',', ' ', ';'])
                            .filter(|s| !s.is_empty())
                            .map(|s| s.parse().ok())
                            .collect();
                        match ws {
                            Some(ws) if !ws.is_empty() => SplitMode::Fixed(ws),
                            _ => {
                                return Some(CsvDialog::Split {
                                    col,
                                    mode,
                                    text,
                                    parts,
                                    keep,
                                    error: Some("Escribe los anchos separados por comas".into()),
                                })
                            }
                        }
                    }
                };
                if let Err(e) = can_rewrite(self) {
                    self.set_message(e);
                    return None;
                }
                let eol = self.tabs[self.active].doc.newline();
                self.csv_spawn(ctx, "Dividir columna", move |snap, c, p| {
                    let parts = if parts == 0 {
                        ops::max_split_parts(snap, &d, col, &m, Some(c))?
                    } else {
                        parts
                    };
                    let mut op = ops::Split {
                        col,
                        mode: m,
                        parts,
                        keep,
                        dialect: d,
                    };
                    let plan =
                        ops::rewrite_plan(snap, &d, &d, eol.as_bytes(), &mut op, Some(c), Some(p))?;
                    Ok(Done::Plan(
                        plan,
                        format!("Columna dividida en {parts}"),
                        None,
                    ))
                });
            }
            CsvDialog::Fill {
                col,
                seq,
                value,
                start,
                step,
                pad,
                prefix,
                suffix,
                only_empty,
            } => {
                let kind = if seq {
                    let (Some(s), Some(st)) = (
                        myedit_csv::values::parse_number(&start, d.decimal_comma),
                        myedit_csv::values::parse_number(&step, d.decimal_comma),
                    ) else {
                        self.set_message("Inicio e incremento deben ser números");
                        return Some(CsvDialog::Fill {
                            col,
                            seq,
                            value,
                            start,
                            step,
                            pad,
                            prefix,
                            suffix,
                            only_empty,
                        });
                    };
                    FillKind::Sequence {
                        start: s,
                        step: st,
                        pad,
                        prefix,
                        suffix,
                        decimal_comma: d.decimal_comma,
                    }
                } else {
                    FillKind::Value(value)
                };
                self.csv_run_op(
                    ctx,
                    "Rellenar columna",
                    Box::new(ops::Fill::new(col, kind, only_empty, d)),
                    None,
                );
            }
            CsvDialog::Sort { keys, unique } => {
                let spec = SortSpec {
                    keys: keys
                        .iter()
                        .map(|&(col, ty, desc)| SortKeySpec {
                            col,
                            ty: KeyType::ALL[ty],
                            desc,
                        })
                        .collect(),
                    unique,
                };
                self.csv_sort(ctx, spec);
            }
            CsvDialog::Dedupe { cols, ignore_case } => {
                self.csv_dedupe(ctx, cols.into_iter().collect(), ignore_case)
            }
            CsvDialog::Convert {
                target,
                custom,
                quote_all,
            } => {
                if target == 5 {
                    if let Err(e) = can_rewrite(self) {
                        self.set_message(e);
                        return None;
                    }
                    let eol = self.tabs[self.active].doc.newline();
                    self.csv_spawn(ctx, "Convertir a ancho fijo", move |snap, c, p| {
                        let widths = ops::column_widths(snap, &d, false, 1000, Some(c), None)?;
                        let mut op = ops::ToFixed { widths, gap: 1, dialect: d };
                        let plan = ops::rewrite_plan(snap, &d, &d, eol.as_bytes(), &mut op, Some(c), Some(p))?;
                        Ok(Done::Plan(plan, "Convertido a columnas de ancho fijo (Columnas de ancho fijo a CSV lo deshace)".into(), None))
                    });
                    // The text is no longer CSV.
                    self.tabs[self.active].csv.view = None;
                    return None;
                }
                let delim = match target {
                    0 => b',',
                    1 => b';',
                    2 => b'\t',
                    3 => b'|',
                    _ => match single_byte(&custom) {
                        Some(b) => b,
                        None => {
                            self.set_message("El separador debe ser un solo carácter");
                            return Some(CsvDialog::Convert {
                                target,
                                custom,
                                quote_all,
                            });
                        }
                    },
                };
                let nd = CsvDialect {
                    delimiter: delim,
                    decimal_comma: delim != b',',
                    ..d
                };
                let op: Box<dyn RowOp> = if quote_all {
                    Box::new(ops::Requote {
                        mode: QuoteMode::All,
                        dialect: d,
                    })
                } else {
                    Box::new(ops::PadColumns { width: 0 })
                };
                self.csv_run_op(
                    ctx,
                    &format!("Convertir a {}", dialect_name(&nd)),
                    op,
                    Some(nd),
                );
            }
            CsvDialog::FromFixed { cuts, target } => {
                let cs: Option<Vec<usize>> = cuts
                    .split([',', ' ', ';'])
                    .filter(|s| !s.is_empty())
                    .map(|s| s.parse().ok())
                    .collect();
                let Some(cs) = cs else {
                    self.set_message("Escribe las posiciones separadas por comas");
                    return Some(CsvDialog::FromFixed { cuts, target });
                };
                let nd = CsvDialect {
                    delimiter: b",;\t"[target],
                    header: true,
                    decimal_comma: target != 0,
                    quote: b'"',
                };
                let t = &mut self.tabs[self.active];
                t.csv.decided = true;
                self.csv_spawn(ctx, "Ancho fijo a CSV", move |snap, c, p| {
                    let plan = ops::fixed_to_csv_plan(snap, &cs, &nd, Some(c), Some(p))?;
                    Ok(Done::Plan(plan, "Convertido a CSV".into(), Some(nd)))
                });
                let t = &mut self.tabs[self.active];
                if t.csv.view.is_none() {
                    t.csv.view = Some(CsvView::new(nd));
                }
            }
            CsvDialog::Pivot {
                rows,
                col,
                value,
                agg,
                total,
            } => {
                if rows.is_empty() {
                    self.set_message("Elige al menos una columna para las filas");
                    return Some(CsvDialog::Pivot {
                        rows,
                        col,
                        value,
                        agg,
                        total,
                    });
                }
                let spec = PivotSpec {
                    rows: rows.into_iter().collect(),
                    column: col,
                    value,
                    agg: Agg::ALL[agg],
                    total,
                };
                self.csv_pivot(ctx, spec);
            }
            CsvDialog::Unpivot {
                ids,
                values,
                attr,
                value,
                skip_empty,
            } => {
                let spec = UnpivotSpec {
                    ids: ids.into_iter().collect(),
                    values: values.into_iter().collect(),
                    attr_name: attr,
                    value_name: value,
                    skip_empty,
                };
                self.csv_unpivot(ctx, spec);
            }
            CsvDialog::Join {
                other,
                keys,
                kind,
                ignore_case,
            } => {
                let Some(o) = other.and_then(|o| self.tab_index(o)) else {
                    self.set_message("Abre el otro CSV en una pestaña y elígelo");
                    return Some(CsvDialog::Join {
                        other,
                        keys,
                        kind,
                        ignore_case,
                    });
                };
                let spec = JoinSpec {
                    left_keys: keys.iter().map(|k| k.0).collect(),
                    right_keys: keys.iter().map(|k| k.1).collect(),
                    kind: JoinKind::ALL[kind],
                    ignore_case,
                };
                self.csv_join(ctx, o, spec);
            }
            CsvDialog::AddHeader { names } => {
                let vals = myedit_csv::record::parse_text(&names, &d)
                    .into_iter()
                    .next()
                    .unwrap_or_default();
                let nd = CsvDialect { header: true, ..d };
                self.csv_run_op(
                    ctx,
                    "Añadir cabecera",
                    Box::new(ops::HeaderOp::Add(vals)),
                    Some(nd),
                );
            }
            CsvDialog::CombineLines { keys, sep } => {
                if keys.is_empty() {
                    self.set_message("Elige al menos una columna clave");
                    return Some(CsvDialog::CombineLines { keys, sep });
                }
                self.csv_run_op(
                    ctx,
                    "Combinar líneas",
                    Box::new(ops::CombineLines::new(keys.into_iter().collect(), sep, d)),
                    None,
                );
            }
            CsvDialog::MoveCopy { to, copy } => {
                let cols = self.csv_cols();
                let p = if copy {
                    let mut map: Vec<ops::Src> = (0..w).map(ops::Src::Col).collect();
                    let at = to.min(w);
                    map.splice(at..at, cols.iter().map(|&c| ops::Src::Col(c)));
                    ops::Permute { map, rest: Some(w) }
                } else {
                    ops::Permute::move_to(&cols, to, w)
                };
                self.csv_run_op(
                    ctx,
                    if copy {
                        "Copiar columnas"
                    } else {
                        "Mover columnas"
                    },
                    Box::new(p),
                    None,
                );
            }
            CsvDialog::EditCell { pos, text } => {
                let t = &mut self.tabs[self.active];
                if let Some(v) = &t.csv.view {
                    match v.set_cell(&mut t.doc, pos, &text) {
                        Ok(true) => self.editor_output(EditorOutput {
                            edited: true,
                            ..Default::default()
                        }),
                        Ok(false) => {}
                        Err(e) => self.set_message(e),
                    }
                }
            }
        }
        None
    }

    pub(super) fn csv_pivot(&mut self, ctx: &Context, spec: PivotSpec) {
        let d = self.csv_dialect();
        let out_d = CsvDialect { header: true, ..d };
        self.csv_output(
            ctx,
            "Tabla dinámica",
            "dinamica",
            out_d,
            move |snap, c, p, w| {
                let n = myedit_csv::pivot::pivot(
                    snap,
                    &d,
                    &spec,
                    SortConfig::default(),
                    Some(c),
                    Some(p),
                    w,
                )?;
                Ok(format!("Tabla dinámica: {n} filas"))
            },
        );
    }

    pub(super) fn csv_unpivot(&mut self, ctx: &Context, spec: UnpivotSpec) {
        let d = self.csv_dialect();
        let out_d = CsvDialect { header: true, ..d };
        self.csv_output(ctx, "Unpivot", "unpivot", out_d, move |snap, c, p, w| {
            let n = myedit_csv::pivot::unpivot(snap, &d, &spec, Some(c), Some(p), w)?;
            Ok(format!("Unpivot: {n} filas"))
        });
    }

    /// Joins the active tab with tab `other` into a new document.
    pub(super) fn csv_join(&mut self, ctx: &Context, other: usize, spec: JoinSpec) {
        let d = self.csv_dialect();
        let ot = &mut self.tabs[other];
        if !matches!(ot.doc.load_state(), LoadState::Ready) {
            self.set_message("El otro documento aún se está cargando");
            return;
        }
        let len = ot.doc.byte_len();
        let head = ot.doc.bytes(0..len.min(myedit_json::SNIFF_BYTES));
        let rd = ot
            .csv
            .view
            .as_ref()
            .map(|v| v.dialect)
            .or_else(|| myedit_json::sniff_csv(ot.doc.path(), &head, len))
            .unwrap_or_default();
        let rsnap = ot.doc.snapshot();
        let out_d = CsvDialect { header: true, ..d };
        self.csv_output(ctx, "Join", "join", out_d, move |snap, c, p, w| {
            let n = myedit_csv::join::join(
                snap,
                &d,
                &rsnap,
                &rd,
                &spec,
                SortConfig::default(),
                Some(c),
                Some(p),
                w,
            )?;
            Ok(format!("Join: {n} filas"))
        });
    }

    /// Whether a CSV job is running (e2e).
    #[cfg_attr(not(feature = "e2e"), allow(dead_code))]
    pub(super) fn csv_busy(&self) -> bool {
        self.csv.job.is_some()
    }
}

/// Status bar text of the CSV job (with its cancel button).
pub(super) fn job_status(ui: &mut Ui, st: &CsvState) {
    let Some(job) = &st.job else { return };
    ui.add(egui::Spinner::new());
    let pct = if job.total == 0 {
        0.0
    } else {
        job.progress.load(Ordering::Relaxed) as f64 / job.total as f64 * 100.0
    };
    ui.label(format!("{}… {:.0} %", job.label, pct.min(100.0)));
    if ui.small_button("Cancelar").clicked() {
        job.cancel.store(true, Ordering::Relaxed);
    }
}

fn col_combo(ui: &mut Ui, id: &str, names: &[String], sel: &mut usize) {
    let text = names
        .get(*sel)
        .cloned()
        .unwrap_or_else(|| format!("{}", *sel + 1));
    egui::ComboBox::from_id_salt(id)
        .selected_text(text)
        .width(220.0)
        .show_ui(ui, |ui| {
            for (i, n) in names.iter().enumerate() {
                ui.selectable_value(sel, i, n);
            }
        });
}

fn opt_col_combo(ui: &mut Ui, id: &str, names: &[String], sel: &mut Option<usize>, none: &str) {
    let text = sel
        .and_then(|s| names.get(s).cloned())
        .unwrap_or_else(|| none.to_string());
    egui::ComboBox::from_id_salt(id)
        .selected_text(text)
        .width(220.0)
        .show_ui(ui, |ui| {
            ui.selectable_value(sel, None, none);
            for (i, n) in names.iter().enumerate() {
                ui.selectable_value(sel, Some(i), n);
            }
        });
}

fn col_checks(ui: &mut Ui, id: &str, names: &[String], set: &mut BTreeSet<usize>) {
    ScrollArea::vertical()
        .id_salt(id)
        .max_height(160.0)
        .show(ui, |ui| {
            for (i, n) in names.iter().enumerate() {
                let mut on = set.contains(&i);
                if ui.checkbox(&mut on, n).changed() {
                    if on {
                        set.insert(i);
                    } else {
                        set.remove(&i);
                    }
                }
            }
        });
}
