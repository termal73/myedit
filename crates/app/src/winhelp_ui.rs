//! Window, desktop and help features of the app (logic in `winhelp.rs`,
//! `print.rs`, `print_sys.rs`, `win_shell.rs`):
//!
//! * printing: preview, printers, PDF export (`file.print`, …);
//! * favorites: menu, bar and "Organizar favoritos";
//! * "Asociar extensiones" (Windows registry / Linux `.desktop` entry);
//! * `myedit://` links and active strings;
//! * window: geometry remembered, start window, minimize all, tray icon;
//! * help: built-in guide with search, keyboard map, feedback report.
//!
//! Child module of `app`.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};

use eframe::egui::{
    self, Align2, Color32, Context, FontId, Pos2, Rect, RichText, Stroke, TextEdit, Ui, Vec2,
    ViewportCommand,
};

use super::app_commands::{AppCommand, AppRegistry};
use super::{MyEditApp, VERSION};
use crate::commands::{Command, Menu, MenuNode};
use crate::instance::{FileArg, Launch};
use crate::print::{self, Job, PageGeom, Rendered, Titles};
use crate::winhelp::{self, ActiveString, Target, Topic};

fn cmd(
    id: &'static str,
    name: &'static str,
    category: Menu,
    run: fn(&mut MyEditApp, &Context),
) -> AppCommand {
    Command::new(id, name, category, run)
}

const FAVORITES: &str = "Favoritos";
const PATH_MENU: &str = "Ruta y carpeta";

// ----------------------------------------------------------------------
// State
// ----------------------------------------------------------------------

pub(super) struct PrintDlg {
    tab: u64,
    selection: bool,
    sel: Option<Range<u64>>,
    job: Result<Job, String>,
    /// Page shown in the preview (0-based).
    page: usize,
    pages: String,
    printers: Vec<String>,
    printer: usize,
    copies: u32,
    /// Options changed: the job is laid out again.
    dirty: bool,
}

/// Some fields are only used on Windows, others only elsewhere.
#[allow(dead_code)]
pub(super) struct AssocDlg {
    /// (extension, associated, default program) as shown.
    rows: Vec<(String, bool, bool)>,
    orig: Vec<(String, bool, bool)>,
    context_menu: bool,
    uri: bool,
    new_ext: String,
    /// Linux: the `.desktop` entry is installed.
    desktop: bool,
    status: Option<(String, bool)>,
}

pub(super) struct HelpDlg {
    topics: Vec<Topic>,
    query: String,
    current: usize,
    focus: bool,
}

pub(super) struct FeedbackDlg {
    kind: usize,
    text: String,
    status: Option<String>,
}

const FEEDBACK_KINDS: [&str; 3] = ["Error", "Sugerencia", "Opinión"];

pub(super) struct ActiveDlg {
    list: Vec<ActiveString>,
    status: Option<String>,
}

/// Hooks of the e2e script (winhelp_e2e.rs).
#[cfg(feature = "e2e")]
impl PrintDlg {
    pub fn job_pages(&self) -> Option<usize> {
        self.job.as_ref().ok().map(Job::page_count)
    }

    pub fn job_gutter(&self) -> usize {
        self.job.as_ref().map_or(0, Job::gutter)
    }

    pub fn set_dirty(&mut self) {
        self.dirty = true;
    }

    pub fn set_pages(&mut self, s: &str) {
        self.pages = s.into();
    }
}

#[cfg(feature = "e2e")]
impl HelpDlg {
    pub fn set_query(&mut self, q: &str) {
        self.query = q.into();
    }

    pub fn current_title(&self) -> Option<String> {
        self.topics.get(self.current).map(|t| t.title.clone())
    }
}

#[cfg(all(feature = "e2e", windows))]
impl AssocDlg {
    pub fn set(&mut self, ext: &str, on: bool, default: bool) {
        match self.rows.iter_mut().find(|r| r.0 == ext) {
            Some(r) => (r.1, r.2) = (on, default),
            None => self.rows.push((ext.into(), on, default)),
        }
    }

    pub fn set_uri(&mut self, on: bool) {
        self.uri = on;
    }
}

#[derive(Default)]
pub(super) struct WhState {
    pub print: Option<PrintDlg>,
    printing: Option<Receiver<Result<String, String>>>,
    pub favorites: Option<Vec<PathBuf>>,
    pub assoc: Option<AssocDlg>,
    pub help: Option<HelpDlg>,
    pub feedback: Option<FeedbackDlg>,
    pub active: Option<ActiveDlg>,
    pub start_open: bool,
    /// Opened at startup: closes by itself once a file is open.
    pub start_auto: bool,
    /// Main window handle (Windows).
    pub hwnd: Option<isize>,
    #[cfg(windows)]
    tray: Option<crate::win_shell::Tray>,
    /// Hidden in the notification area.
    pub in_tray: bool,
    /// The custom title bar was drawn this frame (e2e).
    pub titlebar_drawn: bool,
    /// Right edge of the last menu of the menu bar.
    pub menu_end: f32,
    /// Width of the free (draggable) part of the title bar (e2e).
    pub titlebar_free: f32,
    icon: Option<egui::TextureHandle>,
}

// ----------------------------------------------------------------------
// Commands
// ----------------------------------------------------------------------

fn has_text_tab(a: &MyEditApp) -> Result<(), &'static str> {
    if a.tabs[a.active].doc.line_count().complete {
        Ok(())
    } else {
        Err("El documento aún se está indexando")
    }
}

fn has_file(a: &MyEditApp) -> Result<(), &'static str> {
    if a.tabs[a.active].doc.path().is_some() {
        Ok(())
    } else {
        Err("El documento no tiene archivo")
    }
}

pub(super) fn register(r: &mut AppRegistry) {
    let m = Menu::Archivo;
    r.add(
        cmd("file.print", "Imprimir…", m, |a, _| a.open_print_dialog())
            .keys(&["Ctrl+P"])
            .enabled(has_text_tab)
            .menu(27),
    );
    r.add(
        cmd("file.print_now", "Imprimir ya", m, |a, _| a.print_now())
            .enabled(has_text_tab)
            .tooltip("Imprime todo el documento en la impresora predeterminada, sin preguntar")
            .menu(27),
    );
    r.add(
        cmd("file.export_pdf", "Exportar a PDF…", m, |a, _| {
            a.export_pdf_dialog()
        })
        .enabled(has_text_tab)
        .menu(27),
    );
    r.add(
        cmd("file.copy_link", "Copiar enlace myedit://", m, |a, ctx| {
            a.copy_myedit_link(ctx)
        })
        .enabled(has_file)
        .tooltip("Enlace que abre este archivo en la posición del cursor")
        .menu(25)
        .submenu(PATH_MENU),
    );
    r.add(
        cmd("favorites.add", "Añadir a favoritos", m, |a, ctx| {
            a.add_active_to_favorites(ctx)
        })
        .enabled(has_file)
        .menu(11)
        .submenu(FAVORITES),
    );
    r.add(
        cmd("favorites.manage", "Organizar favoritos…", m, |a, _| {
            a.wh.favorites = Some(a.settings.favorites.clone())
        })
        .menu(11)
        .submenu(FAVORITES),
    );
    r.add_widget(m, Some(FAVORITES), 12, draw_favorites);

    r.add(
        cmd(
            "view.favorites_bar",
            "Barra de favoritos",
            Menu::Ver,
            |a, ctx| {
                a.settings.window.favorites_bar = !a.settings.window.favorites_bar;
                a.mark_settings(ctx.input(|i| i.time));
            },
        )
        .checked(|a| a.settings.window.favorites_bar)
        .menu(5),
    );

    r.add(
        cmd(
            "edit.open_active_string",
            "Abrir la cadena activa",
            Menu::Editar,
            |a, _| a.open_active_string(),
        )
        .tooltip("Abre el enlace, la dirección o la ruta con línea que hay bajo el cursor")
        .menu(95),
    );

    let t = Menu::Herramientas;
    r.add(
        cmd("tools.associate", "Asociar extensiones…", t, |a, _| {
            a.open_assoc_dialog()
        })
        .menu(45),
    );
    r.add(
        cmd("tools.active_strings", "Cadenas activas…", t, |a, _| {
            a.wh.active = Some(ActiveDlg {
                list: a.settings.active_strings.clone(),
                status: None,
            })
        })
        .menu(45),
    );

    let w = Menu::Ventana;
    r.add(
        cmd("window.start", "Ventana de inicio", w, |a, _| {
            a.wh.start_open = true;
            a.wh.start_auto = false;
        })
        .menu(50),
    );
    r.add(
        cmd(
            "window.minimize_all",
            "Minimizar todas las ventanas",
            w,
            |a, ctx| {
                crate::win_shell::minimize_other_windows();
                ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
                let _ = a;
            },
        )
        .menu(50),
    );
    r.add(
        cmd(
            "window.remember_geometry",
            "Recordar posición y tamaño",
            w,
            |a, ctx| {
                a.settings.window.remember = !a.settings.window.remember;
                a.mark_settings(ctx.input(|i| i.time));
            },
        )
        .checked(|a| a.settings.window.remember)
        .menu(55),
    );
    r.add(
        cmd(
            "window.start_on_launch",
            "Mostrar la ventana de inicio al arrancar",
            w,
            |a, ctx| {
                a.settings.window.start_window = !a.settings.window.start_window;
                a.mark_settings(ctx.input(|i| i.time));
            },
        )
        .checked(|a| a.settings.window.start_window)
        .menu(55),
    );
    #[cfg(windows)]
    r.add(
        cmd(
            "window.tray",
            "Icono en la bandeja del sistema",
            w,
            |a, ctx| {
                a.settings.window.tray = !a.settings.window.tray;
                a.mark_settings(ctx.input(|i| i.time));
            },
        )
        .checked(|a| a.settings.window.tray)
        .tooltip(
            "Muestra My Edit en el área de notificación; al minimizar, la ventana se oculta ahí",
        )
        .menu(55),
    );

    let h = Menu::Ayuda;
    r.add(
        cmd("help.contents", "Ayuda", h, |a, _| a.open_help(None))
            .keys(&["F1"])
            .menu(5),
    );
    r.add(
        cmd("help.keymap", "Mapa de teclado", h, |a, _| {
            a.open_keymap_tab()
        })
        .tooltip("Abre la lista de comandos y atajos en una pestaña (se puede imprimir)")
        .menu(5),
    );
    r.add(
        cmd("help.feedback", "Enviar comentarios…", h, |a, _| {
            a.wh.feedback = Some(FeedbackDlg {
                kind: 0,
                text: String::new(),
                status: None,
            })
        })
        .menu(15),
    );
}

fn draw_favorites(a: &mut MyEditApp, ui: &mut Ui) {
    if a.settings.favorites.is_empty() {
        ui.label(RichText::new("(sin favoritos)").weak());
        return;
    }
    let mut open = None;
    for p in &a.settings.favorites {
        let b = ui
            .button(winhelp::favorite_label(p))
            .on_hover_text(p.display().to_string());
        if b.clicked() {
            open = Some(p.clone());
        }
    }
    if let Some(p) = open {
        a.open_favorite(p);
    }
}

// ----------------------------------------------------------------------
// The app side
// ----------------------------------------------------------------------

impl MyEditApp {
    /// A modal dialog of this module is open (shortcuts and editor keys
    /// wait).
    pub(super) fn wh_modal_open(&self) -> bool {
        self.wh.print.is_some()
            || self.wh.favorites.is_some()
            || self.wh.assoc.is_some()
            || self.wh.feedback.is_some()
            || self.wh.active.is_some()
    }

    fn open_favorite(&mut self, p: PathBuf) {
        if p.is_file() {
            self.open_path(p);
        } else {
            self.set_message(format!("El favorito ya no existe: {}", p.display()));
        }
    }

    fn add_active_to_favorites(&mut self, ctx: &Context) {
        let Some(p) = self.tabs[self.active].doc.path().map(Path::to_path_buf) else {
            return;
        };
        if winhelp::add_favorite(&mut self.settings.favorites, &p) {
            self.set_message(format!(
                "Añadido a favoritos: {}",
                winhelp::favorite_label(&p)
            ));
            self.mark_settings(ctx.input(|i| i.time));
        } else if self.settings.favorites.contains(&p) {
            self.set_message("Ya está en favoritos");
        } else {
            self.set_message(format!(
                "La lista de favoritos está llena ({} como máximo)",
                winhelp::MAX_FAVORITES
            ));
        }
    }

    fn copy_myedit_link(&mut self, ctx: &Context) {
        let t = &mut self.tabs[self.active];
        let Some(p) = t.doc.path().map(Path::to_path_buf) else {
            return;
        };
        let pos = t.ed.line_col(&t.doc);
        let link = myedit_shell::uri::make(&p, pos.map(|p| p.0 + 1), pos.map(|p| p.1 + 1));
        ctx.copy_text(link.clone());
        self.set_message(format!("Copiado: {link}"));
    }

    /// Opens a link target found in the text or forwarded by the system.
    pub(super) fn open_target(&mut self, t: Target) {
        match t {
            Target::External(u) => {
                if let Err(e) = crate::win_shell::open_url(&u) {
                    self.errors.push_back(e);
                }
            }
            Target::File { path, line, col } => {
                if !self.confirm_foreign(&path) {
                    return;
                }
                if !path.is_file() {
                    self.set_message(format!("No existe el archivo {}", path.display()));
                    return;
                }
                self.open_launch(Launch {
                    files: vec![FileArg { path, line, col }],
                    ..Default::default()
                });
            }
        }
    }

    /// The active string under the caret (`edit.open_active_string`).
    pub(super) fn open_active_string(&mut self) {
        match self.active_string_at(self.active) {
            None => self.set_message("No hay ninguna cadena activa bajo el cursor"),
            Some((_, target)) => match winhelp::classify(&target) {
                Ok(t) => self.open_target(t),
                Err(e) => self.set_message(e),
            },
        }
    }

    /// The active string under the caret of tab `idx`: `(text, target)`
    /// (macros' `document.ActiveString`, plug-ins' `EE_GET_ACTIVE_STRING`).
    pub(super) fn active_string_at(&self, idx: usize) -> Option<(String, String)> {
        let t = &self.tabs[idx];
        let caret = t.ed.caret();
        let line = t.doc.line_of_offset(caret)?;
        let r = t.doc.line_range(line)?;
        // Lines are read whole: very long ones (minified files) are cut
        // around the caret.
        const WINDOW: u64 = 64 << 10;
        let start = r.start.max(caret.saturating_sub(WINDOW / 2));
        let end = r.end.min(start + WINDOW);
        let text = t.doc.text(start..end).into_owned();
        let at = (caret - start) as usize;
        let at = (0..=at.min(text.len()))
            .rev()
            .find(|i| text.is_char_boundary(*i))
            .unwrap_or(0);
        let (range, target) = winhelp::find_at(&self.settings.active_strings, &text, at)?;
        Some((text[range].to_string(), target))
    }

    // ------------------------------------------------------------------
    // Printing
    // ------------------------------------------------------------------

    fn print_job(&self, tab: usize, sel: Option<Range<u64>>) -> Result<Job, String> {
        let t = &self.tabs[tab];
        let opts = self.settings.print.clone();
        let range = sel.unwrap_or(0..t.doc.byte_len());
        let lex = opts.syntax.then(|| t.ed.display.hl.cx());
        let name = t
            .doc
            .path()
            .map_or_else(|| t.title(), |p| p.display().to_string());
        let date = crate::insert::format_date("%d/%m/%Y %H:%M", &crate::insert::now_local());
        Job::new(
            &t.doc,
            range,
            lex,
            t.ed.display.tab_width as usize,
            PageGeom::from_setup(&self.settings.display.page),
            opts,
            Titles { name, date },
        )
    }

    pub(super) fn open_print_dialog(&mut self) {
        let t = &self.tabs[self.active];
        let s = t.ed.selection();
        let sel = (!s.is_empty()).then_some(s.start..s.end);
        let job = self.print_job(self.active, None);
        self.wh.print = Some(PrintDlg {
            tab: t.id,
            selection: false,
            sel,
            job,
            page: 0,
            pages: String::new(),
            printers: crate::print_sys::printers(),
            printer: 0,
            copies: 1,
            dirty: false,
        });
    }

    fn print_now(&mut self) {
        let printers = crate::print_sys::printers();
        let Some(p) = printers.first().cloned() else {
            self.errors
                .push_back("No hay ninguna impresora instalada".into());
            return;
        };
        match self.print_job(self.active, None) {
            Ok(job) => {
                let all: Vec<usize> = (0..job.page_count()).collect();
                let r = job.render(&self.tabs[self.active].doc, &all);
                self.start_printing(r, p, 1);
            }
            Err(e) => self.errors.push_back(e),
        }
    }

    fn start_printing(&mut self, r: Rendered, printer: String, copies: u32) {
        let (tx, rx) = channel();
        let n = r.pages.len();
        let spawned = std::thread::Builder::new()
            .name("myedit-print".into())
            .spawn(move || {
                let res = crate::print_sys::print(&r, &printer, copies).map(|()| {
                    format!(
                        "Enviado a «{printer}»: {n} página{}",
                        if n == 1 { "" } else { "s" }
                    )
                });
                let _ = tx.send(res);
            });
        match spawned {
            Ok(_) => {
                self.wh.printing = Some(rx);
                self.set_message("Imprimiendo…");
            }
            Err(e) => self.errors.push_back(format!("No se pudo imprimir: {e}")),
        }
    }

    fn export_pdf_dialog(&mut self) {
        let job = match self.print_job(self.active, None) {
            Ok(j) => j,
            Err(e) => {
                self.errors.push_back(e);
                return;
            }
        };
        let all: Vec<usize> = (0..job.page_count()).collect();
        let r = job.render(&self.tabs[self.active].doc, &all);
        self.save_pdf(r);
    }

    /// Asks where to save and writes the PDF.
    fn save_pdf(&mut self, r: Rendered) {
        let t = &self.tabs[self.active];
        let stem = t
            .doc
            .path()
            .and_then(|p| p.file_stem())
            .map_or_else(|| t.title(), |s| s.to_string_lossy().into_owned());
        let mut d = rfd::FileDialog::new()
            .set_title("Exportar a PDF")
            .set_file_name(format!("{stem}.pdf"))
            .add_filter("PDF", &["pdf"]);
        if let Some(dir) = t.doc.path().and_then(Path::parent) {
            d = d.set_directory(dir);
        }
        if let Some(p) = d.save_file() {
            self.write_pdf(&r, &p);
        }
    }

    pub(super) fn write_pdf(&mut self, r: &Rendered, path: &Path) -> bool {
        match std::fs::write(path, print::pdf(r)) {
            Ok(()) => {
                self.set_message(format!(
                    "PDF guardado: {} ({} páginas)",
                    path.display(),
                    r.pages.len()
                ));
                true
            }
            Err(e) => {
                self.errors
                    .push_back(format!("No se pudo guardar {}: {e}", path.display()));
                false
            }
        }
    }

    /// The pages of the print dialog chosen by the user, rendered.
    pub(super) fn print_dialog_render(&self) -> Result<Rendered, String> {
        let d = self
            .wh
            .print
            .as_ref()
            .ok_or("No hay vista previa abierta")?;
        let job = d.job.as_ref().map_err(Clone::clone)?;
        let tab = self
            .tabs
            .iter()
            .find(|t| t.id == d.tab)
            .ok_or("La pestaña se ha cerrado")?;
        let pages = print::parse_pages(&d.pages, job.page_count())?;
        Ok(job.render(&tab.doc, &pages))
    }

    fn print_dialog(&mut self, ctx: &Context) {
        let Some(mut d) = self.wh.print.take() else {
            return;
        };
        let Some(ti) = self.tabs.iter().position(|t| t.id == d.tab) else {
            return;
        };
        if d.dirty {
            d.dirty = false;
            let sel = d.selection.then(|| d.sel.clone()).flatten();
            d.job = self.print_job(ti, sel);
            d.page = 0;
        }
        enum Act {
            None,
            Close,
            Print,
            Pdf,
            PageSetup,
        }
        let mut act = Act::None;
        let total = d.job.as_ref().map_or(0, Job::page_count);
        let r = egui::Modal::new(egui::Id::unique("print-dialog")).show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 80.0).clamp(560.0, 1100.0));
            ui.heading(crate::i18n::tr("Imprimir"));
            ui.add_space(4.0);
            ui.horizontal_top(|ui| {
                // Options.
                ui.vertical(|ui| {
                    ui.set_width(250.0);
                    let o = &mut self.settings.print;
                    let mut changed = false;
                    changed |= ui
                        .checkbox(&mut o.header, "Encabezado (archivo y fecha)")
                        .changed();
                    changed |= ui
                        .checkbox(&mut o.footer, "Pie (número de página)")
                        .changed();
                    changed |= ui
                        .checkbox(&mut o.line_numbers, "Números de línea")
                        .changed();
                    changed |= ui.checkbox(&mut o.syntax, "Colores de sintaxis").changed();
                    ui.add_enabled_ui(d.sel.is_some(), |ui| {
                        changed |= ui.checkbox(&mut d.selection, "Solo la selección").changed();
                    });
                    if changed {
                        d.dirty = true;
                        self.settings_dirty = Some(ctx.input(|i| i.time) + 1.0);
                    }
                    let p = self.settings.display.page;
                    ui.label(
                        RichText::new(format!(
                            "{} {}, márgenes {:.0} mm, letra {:.0} pt",
                            p.paper.name(),
                            if p.landscape {
                                "horizontal"
                            } else {
                                "vertical"
                            },
                            p.margin_mm,
                            p.font_pt
                        ))
                        .weak(),
                    );
                    if ui.button("Página…").clicked() {
                        act = Act::PageSetup;
                    }
                    ui.separator();
                    ui.label("Páginas (vacío: todas; p. ej. 1-3, 5):");
                    ui.add(TextEdit::singleline(&mut d.pages).desired_width(200.0));
                    if let Ok(job) = &d.job {
                        if let Err(e) = print::parse_pages(&d.pages, job.page_count()) {
                            ui.colored_label(ui.visuals().error_fg_color, e);
                        }
                    }
                    ui.separator();
                    ui.label("Impresora:");
                    if d.printers.is_empty() {
                        ui.label(RichText::new("No hay impresoras instaladas").weak());
                    } else {
                        egui::ComboBox::from_id_salt("printer")
                            .width(230.0)
                            .selected_text(d.printers[d.printer.min(d.printers.len() - 1)].clone())
                            .show_ui(ui, |ui| {
                                for (i, p) in d.printers.iter().enumerate() {
                                    ui.selectable_value(&mut d.printer, i, p);
                                }
                            });
                    }
                    ui.horizontal(|ui| {
                        ui.label("Copias:");
                        ui.add(egui::DragValue::new(&mut d.copies).range(1..=99));
                    });
                });
                ui.separator();
                // Preview.
                ui.vertical(|ui| match &d.job {
                    Err(e) => {
                        ui.colored_label(ui.visuals().error_fg_color, e);
                    }
                    Ok(job) => {
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(d.page > 0, egui::Button::new("Anterior"))
                                .clicked()
                            {
                                d.page -= 1;
                            }
                            ui.label(format!("Página {} de {total}", d.page + 1));
                            if ui
                                .add_enabled(d.page + 1 < total, egui::Button::new("Siguiente"))
                                .clicked()
                            {
                                d.page += 1;
                            }
                        });
                        let r = job.render(&self.tabs[ti].doc, &[d.page]);
                        let h = (ctx.content_rect().height() - 260.0).clamp(240.0, 900.0);
                        draw_preview(ui, &r, h);
                    }
                });
            });
            ui.separator();
            ui.horizontal(|ui| {
                let ok = d.job.is_ok();
                let can_print = ok && !d.printers.is_empty() && self.wh.printing.is_none();
                if ui
                    .add_enabled(can_print, egui::Button::new("Imprimir"))
                    .clicked()
                {
                    act = Act::Print;
                }
                if ui
                    .add_enabled(ok, egui::Button::new("Exportar a PDF…"))
                    .clicked()
                {
                    act = Act::Pdf;
                }
                if ui.button("Cerrar").clicked() {
                    act = Act::Close;
                }
            });
        });
        if r.should_close() {
            act = Act::Close;
        }
        let printer = d.printers.get(d.printer).cloned();
        let copies = d.copies;
        self.wh.print = Some(d);
        match act {
            Act::None => {}
            Act::Close => {
                self.wh.print = None;
                self.focus_editor = true;
            }
            Act::PageSetup => {
                self.wh.print = None;
                let _ = self.run_command(ctx, "view.wrap.page_setup");
            }
            Act::Print | Act::Pdf => match self.print_dialog_render() {
                Err(e) => self.errors.push_back(e),
                Ok(r) => {
                    if matches!(act, Act::Print) {
                        if let Some(p) = printer {
                            self.start_printing(r, p, copies);
                            self.wh.print = None;
                        }
                    } else {
                        self.save_pdf(r);
                    }
                }
            },
        }
    }

    // ------------------------------------------------------------------
    // Associations
    // ------------------------------------------------------------------

    #[cfg(windows)]
    pub(super) fn assoc_roots() -> myedit_shell::assoc::Roots {
        // e2e runs work on a test key, never on the real associations.
        #[cfg(feature = "e2e")]
        if let Some(r) = std::env::var("MYEDIT_E2E_ASSOC_ROOT")
            .ok()
            .and_then(|k| myedit_shell::assoc::Roots::test_from(&k))
        {
            return r;
        }
        myedit_shell::assoc::Roots::user()
    }

    pub(super) fn open_assoc_dialog(&mut self) {
        #[cfg(windows)]
        let d = {
            use myedit_shell::assoc;
            let r = Self::assoc_roots();
            let mut exts: Vec<String> = assoc::KNOWN_EXTS.iter().map(|e| e.to_string()).collect();
            for e in assoc::associated_exts(&r) {
                if !exts.contains(&e) {
                    exts.push(e);
                }
            }
            let rows: Vec<(String, bool, bool)> = exts
                .into_iter()
                .map(|e| {
                    let s = assoc::ext_state(&r, &e);
                    (e, s.associated, s.default)
                })
                .collect();
            AssocDlg {
                orig: rows.clone(),
                rows,
                context_menu: assoc::context_menu(&r),
                uri: assoc::uri_scheme(&r),
                new_ext: String::new(),
                desktop: false,
                status: None,
            }
        };
        #[cfg(not(windows))]
        let d = AssocDlg {
            rows: Vec::new(),
            orig: Vec::new(),
            context_menu: false,
            uri: false,
            new_ext: String::new(),
            desktop: myedit_shell::desktop::applications_dir()
                .is_some_and(|d| myedit_shell::desktop::installed(&d)),
            status: None,
        };
        self.wh.assoc = Some(d);
    }

    /// Applies the associations dialog. Errors are user messages.
    #[cfg(windows)]
    pub(super) fn apply_assoc(d: &AssocDlg) -> Result<String, String> {
        use myedit_shell::assoc;
        let r = Self::assoc_roots();
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let err = |e: std::io::Error| format!("No se pudo cambiar el registro: {e}");
        assoc::register_app(&r, &exe).map_err(err)?;
        let mut n = 0;
        for (ext, on, def) in &d.rows {
            let was = d.orig.iter().find(|o| o.0 == *ext);
            if was == Some(&(ext.clone(), *on, *def)) {
                continue;
            }
            if *on {
                assoc::associate(&r, &exe, ext, *def).map_err(err)?;
            } else if was.is_some_and(|w| w.1) {
                assoc::unassociate(&r, ext).map_err(err)?;
            }
            n += 1;
        }
        assoc::set_context_menu(&r, &exe, d.context_menu).map_err(err)?;
        assoc::set_uri_scheme(&r, &exe, d.uri).map_err(err)?;
        Ok(format!(
            "Asociaciones guardadas ({n} extensiones cambiadas)"
        ))
    }

    #[cfg(not(windows))]
    fn apply_assoc(d: &AssocDlg) -> Result<String, String> {
        use myedit_shell::desktop;
        let dir =
            desktop::applications_dir().ok_or("No se encuentra la carpeta de aplicaciones")?;
        let err = |e: std::io::Error| e.to_string();
        if d.desktop {
            let exec = std::env::var_os("APPIMAGE")
                .map(PathBuf::from)
                .or_else(|| std::env::current_exe().ok())
                .ok_or("No se encuentra el ejecutable")?;
            let p = desktop::install(&dir, &exec.to_string_lossy(), "myedit").map_err(err)?;
            Ok(format!("Entrada instalada: {}", p.display()))
        } else {
            desktop::uninstall(&dir).map_err(err)?;
            Ok("Entrada del menú de aplicaciones quitada".into())
        }
    }

    fn assoc_dialog(&mut self, ctx: &Context) {
        let Some(mut d) = self.wh.assoc.take() else {
            return;
        };
        let mut close = false;
        let mut apply = false;
        let r = egui::Modal::new(egui::Id::unique("assoc-dialog")).show(ctx, |ui| {
            ui.set_width(460.0);
            ui.heading(crate::i18n::tr("Asociar extensiones"));
            #[cfg(windows)]
            {
                ui.label("Solo para tu usuario (no necesita permisos de administrador). Al quitar una asociación se recupera el programa anterior.");
                ui.add_space(4.0);
                egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                    egui::Grid::new("assoc-grid").striped(true).show(ui, |ui| {
                        ui.label(RichText::new("Extensión").strong());
                        ui.label(RichText::new("Abrir con My Edit").strong());
                        ui.label(RichText::new("Predeterminado").strong());
                        ui.end_row();
                        for (ext, on, def) in &mut d.rows {
                            ui.label(format!(".{ext}"));
                            ui.checkbox(on, "");
                            ui.add_enabled(*on, egui::Checkbox::new(def, ""));
                            if !*on {
                                *def = false;
                            }
                            ui.end_row();
                        }
                    });
                });
                ui.horizontal(|ui| {
                    ui.add(TextEdit::singleline(&mut d.new_ext).hint_text("otra extensión").desired_width(120.0));
                    if ui.button("Añadir").clicked() {
                        match myedit_shell::assoc::normalize_ext(&d.new_ext) {
                            Some(e) if !d.rows.iter().any(|r| r.0 == e) => {
                                d.rows.push((e, true, false));
                                d.new_ext.clear();
                            }
                            Some(_) => d.new_ext.clear(),
                            None => d.status = Some(("Extensión no válida".into(), false)),
                        }
                    }
                    if ui.button("Marcar las habituales").clicked() {
                        for r in &mut d.rows {
                            if myedit_shell::assoc::DEFAULT_EXTS.contains(&r.0.as_str()) {
                                r.1 = true;
                            }
                        }
                    }
                });
                ui.separator();
                ui.checkbox(&mut d.context_menu, "«Abrir con My Edit» en el menú contextual de los archivos");
                ui.checkbox(&mut d.uri, "Abrir los enlaces myedit:// con My Edit");
            }
            #[cfg(not(windows))]
            {
                ui.label("Instala la entrada de My Edit en el menú de aplicaciones, con los tipos de archivo de texto y el esquema myedit://.");
                ui.checkbox(&mut d.desktop, "Entrada en el menú de aplicaciones");
            }
            if let Some((s, ok)) = &d.status {
                let c = if *ok { ui.visuals().text_color() } else { ui.visuals().error_fg_color };
                ui.colored_label(c, s);
            }
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("Aplicar").clicked() {
                    apply = true;
                }
                if ui.button("Cerrar").clicked() {
                    close = true;
                }
            });
        });
        if apply {
            d.status = Some(match Self::apply_assoc(&d) {
                Ok(m) => {
                    d.orig = d.rows.clone();
                    (m, true)
                }
                Err(e) => (e, false),
            });
        }
        if close || r.should_close() {
            self.focus_editor = true;
        } else {
            self.wh.assoc = Some(d);
        }
    }

    // ------------------------------------------------------------------
    // Favorites dialog and bar
    // ------------------------------------------------------------------

    fn favorites_dialog(&mut self, ctx: &Context) {
        let Some(mut list) = self.wh.favorites.take() else {
            return;
        };
        let mut done = None;
        let r = egui::Modal::new(egui::Id::unique("favorites-dialog")).show(ctx, |ui| {
            ui.set_width(520.0);
            ui.heading(crate::i18n::tr("Organizar favoritos"));
            if list.is_empty() {
                ui.label(RichText::new("No hay favoritos").weak());
            }
            let mut op = None;
            egui::ScrollArea::vertical()
                .max_height(300.0)
                .show(ui, |ui| {
                    for (i, p) in list.iter().enumerate() {
                        ui.horizontal(|ui| {
                            if ui.small_button("↑").on_hover_text("Subir").clicked() {
                                op = Some((i, 0));
                            }
                            if ui.small_button("↓").on_hover_text("Bajar").clicked() {
                                op = Some((i, 1));
                            }
                            if ui.small_button("✕").on_hover_text("Quitar").clicked() {
                                op = Some((i, 2));
                            }
                            ui.label(winhelp::favorite_label(p))
                                .on_hover_text(p.display().to_string());
                            ui.label(RichText::new(p.display().to_string()).weak().small());
                        });
                    }
                });
            match op {
                Some((i, 0)) => {
                    winhelp::move_favorite(&mut list, i, true);
                }
                Some((i, 1)) => {
                    winhelp::move_favorite(&mut list, i, false);
                }
                Some((i, _)) => {
                    list.remove(i);
                }
                None => {}
            }
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("Añadir archivos…").clicked() {
                    for f in rfd::FileDialog::new()
                        .set_title("Añadir a favoritos")
                        .pick_files()
                        .unwrap_or_default()
                    {
                        winhelp::add_favorite(&mut list, &f);
                    }
                }
                if let Some(p) = self.tabs[self.active].doc.path() {
                    if ui.button("Añadir el archivo activo").clicked() {
                        winhelp::add_favorite(&mut list, p);
                    }
                }
            });
            ui.horizontal(|ui| {
                if ui.button("Aceptar").clicked() {
                    done = Some(true);
                }
                if ui.button("Cancelar").clicked() {
                    done = Some(false);
                }
            });
        });
        if r.should_close() && done.is_none() {
            done = Some(false);
        }
        match done {
            None => self.wh.favorites = Some(list),
            Some(save) => {
                if save {
                    self.settings.favorites = list;
                    self.mark_settings(ctx.input(|i| i.time));
                }
                self.focus_editor = true;
            }
        }
    }

    pub(super) fn favorites_bar(&mut self, ui: &mut Ui) {
        let mut open = None;
        let mut add = false;
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("★").weak());
            if self.settings.favorites.is_empty() {
                ui.label(RichText::new("Sin favoritos").weak());
            }
            for p in &self.settings.favorites {
                if ui
                    .small_button(winhelp::favorite_label(p))
                    .on_hover_text(p.display().to_string())
                    .clicked()
                {
                    open = Some(p.clone());
                }
            }
            if self.tabs[self.active].doc.path().is_some()
                && ui
                    .small_button("+")
                    .on_hover_text("Añadir el archivo activo a favoritos")
                    .clicked()
            {
                add = true;
            }
        });
        if let Some(p) = open {
            self.open_favorite(p);
        }
        if add {
            let ctx = ui.ctx().clone();
            self.add_active_to_favorites(&ctx);
        }
    }

    // ------------------------------------------------------------------
    // Active strings dialog
    // ------------------------------------------------------------------

    fn active_strings_dialog(&mut self, ctx: &Context) {
        let Some(mut d) = self.wh.active.take() else {
            return;
        };
        let mut done = None;
        let r = egui::Modal::new(egui::Id::unique("active-dialog")).show(ctx, |ui| {
            ui.set_width(640.0);
            ui.heading(crate::i18n::tr("Cadenas activas"));
            ui.label("Texto que funciona como enlace (Editar › Abrir la cadena activa). El destino usa $0 para todo el texto encontrado y $1, $2… para sus grupos.");
            let mut remove = None;
            egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                egui::Grid::new("active-grid").striped(true).show(ui, |ui| {
                    ui.label("");
                    ui.label(RichText::new("Nombre").strong());
                    ui.label(RichText::new("Expresión regular").strong());
                    ui.label(RichText::new("Destino").strong());
                    ui.label("");
                    ui.end_row();
                    for (i, a) in d.list.iter_mut().enumerate() {
                        ui.checkbox(&mut a.enabled, "");
                        ui.add(TextEdit::singleline(&mut a.name).desired_width(130.0));
                        let bad = winhelp::validate(a).is_err();
                        let mut pat = TextEdit::singleline(&mut a.pattern)
                            .font(egui::TextStyle::Monospace)
                            .desired_width(240.0);
                        if bad {
                            pat = pat.text_color(ui.visuals().error_fg_color);
                        }
                        ui.add(pat);
                        ui.add(
                            TextEdit::singleline(&mut a.target)
                                .font(egui::TextStyle::Monospace)
                                .desired_width(150.0),
                        );
                        if ui.small_button("✕").clicked() {
                            remove = Some(i);
                        }
                        ui.end_row();
                    }
                });
            });
            if let Some(i) = remove {
                d.list.remove(i);
            }
            ui.horizontal(|ui| {
                if ui.button("Añadir").clicked() {
                    d.list.push(ActiveString {
                        name: "Nueva".into(),
                        pattern: String::new(),
                        target: "$0".into(),
                        enabled: true,
                    });
                }
                if ui.button("Restaurar predeterminadas").clicked() {
                    d.list = winhelp::default_active_strings();
                }
            });
            if let Some(s) = &d.status {
                ui.colored_label(ui.visuals().error_fg_color, s);
            }
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("Aceptar").clicked() {
                    done = Some(true);
                }
                if ui.button("Cancelar").clicked() {
                    done = Some(false);
                }
            });
        });
        if r.should_close() && done.is_none() {
            done = Some(false);
        }
        match done {
            Some(true) => {
                let bad = d.list.iter().find_map(|a| {
                    winhelp::validate(a)
                        .err()
                        .map(|e| format!("«{}»: {e}", a.name))
                });
                match bad {
                    Some(e) => {
                        d.status = Some(e);
                        self.wh.active = Some(d);
                    }
                    None => {
                        self.settings.active_strings = d.list;
                        self.mark_settings(ctx.input(|i| i.time));
                        self.focus_editor = true;
                    }
                }
            }
            Some(false) => self.focus_editor = true,
            None => self.wh.active = Some(d),
        }
    }

    // ------------------------------------------------------------------
    // Help, keyboard map, feedback
    // ------------------------------------------------------------------

    pub(super) fn open_help(&mut self, topic: Option<&str>) {
        let topics = winhelp::topics(winhelp::HELP_MD);
        let current = topic
            .and_then(|t| topics.iter().position(|x| x.title == t))
            .unwrap_or(0);
        self.wh.help = Some(HelpDlg {
            topics,
            query: String::new(),
            current,
            focus: true,
        });
    }

    fn help_window(&mut self, ctx: &Context) {
        let Some(mut d) = self.wh.help.take() else {
            return;
        };
        let mut open = true;
        egui::Window::new(crate::i18n::tr("Ayuda de My Edit"))
            .id(egui::Id::unique("help-window"))
            .open(&mut open)
            .default_size([860.0, 540.0])
            .default_pos(ctx.content_rect().center() - egui::vec2(430.0, 270.0))
            .resizable(true)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Buscar:");
                    let r = ui.add(
                        TextEdit::singleline(&mut d.query)
                            .hint_text("palabras de la ayuda")
                            .desired_width(280.0),
                    );
                    if std::mem::take(&mut d.focus) {
                        r.request_focus();
                    }
                });
                ui.separator();
                let hits = winhelp::search(&d.topics, &d.query);
                if !hits.is_empty() && !hits.contains(&d.current) {
                    d.current = hits[0];
                }
                ui.horizontal_top(|ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("help-topics")
                        .max_width(210.0)
                        .show(ui, |ui| {
                            ui.set_width(200.0);
                            if hits.is_empty() {
                                ui.label(RichText::new("Ningún tema coincide").weak());
                            }
                            for &i in &hits {
                                if ui
                                    .selectable_label(i == d.current, &d.topics[i].title)
                                    .clicked()
                                {
                                    d.current = i;
                                }
                            }
                        });
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .id_salt("help-body")
                        .show(ui, |ui| {
                            ui.vertical(|ui| {
                                ui.set_max_width(ui.available_width().min(620.0));
                                if let Some(t) =
                                    d.topics.get(d.current).filter(|_| !hits.is_empty())
                                {
                                    ui.heading(&t.title);
                                    ui.add_space(6.0);
                                    help_body(ui, &t.body);
                                }
                            });
                        });
                });
            });
        if open {
            self.wh.help = Some(d);
        } else {
            self.focus_editor = true;
        }
    }

    /// The keyboard map as Markdown: every command by menu with its
    /// current shortcuts (overrides included).
    pub(super) fn keymap_document(&self) -> String {
        let reg = self.cmds.reg.clone();
        let mut out = format!(
            "# Mapa de teclado de My Edit {VERSION}\n\nAtajos actuales (incluidos los cambiados en *Herramientas › Atajos de teclado…*). Los comandos sin atajo se ejecutan desde el menú o la paleta (`Ctrl+Shift+P`).\n"
        );
        fn walk(nodes: &[MenuNode], path: &str, out: &mut Vec<(usize, String)>) {
            for n in nodes {
                match n {
                    MenuNode::Command(i) => out.push((*i, path.to_string())),
                    MenuNode::Submenu(name, items) => walk(items, &format!("{path} › {name}"), out),
                    _ => {}
                }
            }
        }
        let mut seen = vec![false; reg.commands().len()];
        let row = |i: usize, place: &str| {
            let c = &reg.commands()[i];
            let keys = self.cmds.all_labels(i);
            let keys = if keys.is_empty() {
                "—".to_string()
            } else {
                keys
            };
            format!(
                "| {} | {} | {} |\n",
                c.name.replace('|', "\\|"),
                keys.replace('|', "\\|"),
                place
            )
        };
        for m in Menu::ALL {
            let mut items = Vec::new();
            walk(&reg.menu_tree(m), m.title(), &mut items);
            out += &format!(
                "\n## {}\n\n| Comando | Atajo | Menú |\n|---|---|---|\n",
                m.title()
            );
            for (i, place) in items {
                seen[i] = true;
                out += &row(i, &place);
            }
        }
        out += "\n## Solo en la paleta o con atajo\n\n| Comando | Atajo | Categoría |\n|---|---|---|\n";
        for (i, c) in reg.commands().iter().enumerate() {
            if !seen[i] {
                out += &row(i, c.category.title());
            }
        }
        out
    }

    pub(super) fn open_keymap_tab(&mut self) {
        let text = self.keymap_document();
        self.new_tab();
        let t = &mut self.tabs[self.active];
        t.title_override = Some("Mapa de teclado".into());
        t.ed.display
            .hl
            .set_manual(crate::highlight::language_index("markdown"));
        self.insert_text(&text);
        let t = &mut self.tabs[self.active];
        t.ed.set_caret(&mut t.doc, 0, false);
    }

    fn feedback_dialog(&mut self, ctx: &Context) {
        let Some(mut d) = self.wh.feedback.take() else {
            return;
        };
        let mut close = false;
        let report = winhelp::feedback_report(
            FEEDBACK_KINDS[d.kind],
            &d.text,
            VERSION,
            &winhelp::system_description(),
        );
        let r = egui::Modal::new(egui::Id::unique("feedback-dialog")).show(ctx, |ui| {
            ui.set_width(520.0);
            ui.heading(crate::i18n::tr("Enviar comentarios"));
            ui.label("Cuéntanos qué falla o qué echas en falta. My Edit no envía nada por internet: copia el informe o guárdalo y mándalo por el canal que prefieras. Solo incluye tu texto, la versión y el sistema (nunca nombres ni contenido de archivos).");
            ui.horizontal(|ui| {
                for (i, k) in FEEDBACK_KINDS.iter().enumerate() {
                    ui.radio_value(&mut d.kind, i, *k);
                }
            });
            ui.add(
                TextEdit::multiline(&mut d.text)
                    .hint_text("Qué ha pasado, qué esperabas, cómo reproducirlo…")
                    .desired_rows(8)
                    .desired_width(f32::INFINITY),
            );
            ui.label(RichText::new(format!("My Edit {VERSION} · {}", winhelp::system_description())).weak());
            if let Some(s) = &d.status {
                ui.label(s);
            }
            ui.separator();
            ui.horizontal(|ui| {
                let has = !d.text.trim().is_empty();
                if ui.add_enabled(has, egui::Button::new("Copiar el informe")).clicked() {
                    ctx.copy_text(report.clone());
                    d.status = Some("Informe copiado al portapapeles".into());
                }
                if ui.add_enabled(has, egui::Button::new("Guardar…")).clicked() {
                    if let Some(p) = rfd::FileDialog::new()
                        .set_title("Guardar el informe")
                        .set_file_name("comentarios-myedit.txt")
                        .save_file()
                    {
                        d.status = Some(match std::fs::write(&p, &report) {
                            Ok(()) => format!("Guardado en {}", p.display()),
                            Err(e) => format!("No se pudo guardar: {e}"),
                        });
                    }
                }
                if ui.button("Cerrar").clicked() {
                    close = true;
                }
            });
        });
        if close || r.should_close() {
            self.focus_editor = true;
        } else {
            self.wh.feedback = Some(d);
        }
    }

    // ------------------------------------------------------------------
    // Start window
    // ------------------------------------------------------------------

    fn start_window(&mut self, ctx: &Context) {
        if !self.wh.start_open {
            return;
        }
        // Shown at startup: closes by itself once there is something to edit.
        if self.wh.start_auto && (self.tabs.len() > 1 || !self.tabs[0].is_pristine()) {
            self.wh.start_open = false;
            return;
        }
        enum Act {
            New,
            Open,
            File(PathBuf),
            Help,
        }
        let mut act = None;
        let mut open = true;
        egui::Window::new(crate::i18n::tr("Inicio"))
            .id(egui::Id::unique("start-window"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_width(520.0);
                ui.horizontal(|ui| {
                    ui.heading(format!("My Edit {VERSION}"));
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Nuevo").clicked() {
                        act = Some(Act::New);
                    }
                    if ui.button("Abrir…").clicked() {
                        act = Some(Act::Open);
                    }
                    if ui.button("Ayuda").clicked() {
                        act = Some(Act::Help);
                    }
                });
                ui.separator();
                ui.columns(2, |cols| {
                    cols[0].label(RichText::new("Recientes").strong());
                    if self.settings.recent.is_empty() {
                        cols[0].label(RichText::new("(ninguno)").weak());
                    }
                    for p in self.settings.recent.iter().take(10) {
                        if cols[0]
                            .link(winhelp::favorite_label(p))
                            .on_hover_text(p.display().to_string())
                            .clicked()
                        {
                            act = Some(Act::File(p.clone()));
                        }
                    }
                    cols[1].label(RichText::new("Favoritos").strong());
                    if self.settings.favorites.is_empty() {
                        cols[1].label(RichText::new("(ninguno)").weak());
                    }
                    for p in self.settings.favorites.iter().take(10) {
                        if cols[1]
                            .link(winhelp::favorite_label(p))
                            .on_hover_text(p.display().to_string())
                            .clicked()
                        {
                            act = Some(Act::File(p.clone()));
                        }
                    }
                });
                ui.separator();
                let mut show = self.settings.window.start_window;
                if ui.checkbox(&mut show, "Mostrar al arrancar").changed() {
                    self.settings.window.start_window = show;
                    self.settings_dirty = Some(ctx.input(|i| i.time) + 1.0);
                }
            });
        if !open || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.wh.start_open = false;
            self.focus_editor = true;
        }
        if let Some(a) = act {
            self.wh.start_open = false;
            match a {
                Act::New => self.focus_editor = true,
                Act::Open => self.open_dialog(),
                Act::File(p) => self.open_favorite(p),
                Act::Help => self.open_help(None),
            }
        }
    }

    // ------------------------------------------------------------------
    // Per frame
    // ------------------------------------------------------------------

    /// Window geometry, tray icon and printing results; before the panels.
    pub(super) fn winhelp_before(&mut self, ctx: &Context, hwnd: Option<isize>) {
        if self.wh.hwnd.is_none() {
            self.wh.hwnd = hwnd;
        }
        let now = ctx.input(|i| i.time);
        let (outer, inner, max, min) = ctx.input(|i| {
            let v = i.viewport();
            (v.outer_rect, v.inner_rect, v.maximized, v.minimized)
        });
        if !self.wh.in_tray
            && self.settings.window.record(
                outer.map(|r| [r.min.x, r.min.y]),
                inner.map(|r| [r.width(), r.height()]),
                max.unwrap_or(false),
                min.unwrap_or(false),
            )
        {
            self.mark_settings(now);
        }
        #[cfg(windows)]
        self.tray_frame(ctx, min.unwrap_or(false));
        if let Some(rx) = &self.wh.printing {
            match rx.try_recv() {
                Ok(r) => {
                    self.wh.printing = None;
                    match r {
                        Ok(m) => self.set_message(m),
                        Err(e) => self.errors.push_back(e),
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(200))
                }
                Err(_) => self.wh.printing = None,
            }
        }
    }

    #[cfg(windows)]
    fn tray_frame(&mut self, ctx: &Context, minimized: bool) {
        use crate::win_shell::{Tray, TrayEvent};
        let want = self.settings.window.tray;
        match (&self.wh.tray, want, self.wh.hwnd) {
            (None, true, Some(h)) => self.wh.tray = Tray::start(h, ctx.clone()),
            (Some(_), false, _) => {
                self.wh.tray = None;
                self.wh.in_tray = false;
            }
            _ => {}
        }
        let Some(tray) = &self.wh.tray else {
            return;
        };
        let mut exit = false;
        while let Some(ev) = tray.try_recv() {
            self.wh.in_tray = false;
            exit |= ev == TrayEvent::Exit;
        }
        if exit {
            ctx.send_viewport_cmd(ViewportCommand::Close);
        } else if minimized && !self.wh.in_tray {
            if let Some(h) = self.wh.hwnd {
                crate::win_shell::hide_window(h);
                self.wh.in_tray = true;
            }
        }
    }

    /// The dialogs and windows of this module; after the central area.
    pub(super) fn winhelp_after(&mut self, ctx: &Context) {
        self.start_window(ctx);
        self.help_window(ctx);
        self.print_dialog(ctx);
        self.favorites_dialog(ctx);
        self.assoc_dialog(ctx);
        self.active_strings_dialog(ctx);
        self.feedback_dialog(ctx);
    }

    /// The program icon as a texture (title bar).
    pub(super) fn app_icon(&mut self, ctx: &Context) -> egui::TextureHandle {
        self.wh
            .icon
            .get_or_insert_with(|| {
                let n = 32;
                let img = egui::ColorImage::from_rgba_unmultiplied(
                    [n, n],
                    &crate::icon::render(n as u32),
                );
                ctx.load_texture("app-icon", img, egui::TextureOptions::LINEAR)
            })
            .clone()
    }
}

/// Renders the help text: `### ` subheadings, `- ` bullets, `` `code` ``
/// and `*emphasis*`.
fn help_body(ui: &mut Ui, body: &str) {
    let mut para = String::new();
    let flush = |ui: &mut Ui, para: &mut String| {
        if !para.trim().is_empty() {
            rich_line(ui, para.trim(), "");
            ui.add_space(4.0);
        }
        para.clear();
    };
    let mut bullet: Option<String> = None;
    for line in body.lines() {
        let l = line.trim_end();
        if let Some(b) = l.strip_prefix("- ") {
            flush(ui, &mut para);
            if let Some(prev) = bullet.take() {
                rich_line(ui, &prev, "•  ");
            }
            bullet = Some(b.to_string());
        } else if let Some(b) = bullet
            .as_mut()
            .filter(|_| l.starts_with("  ") && !l.trim().is_empty())
        {
            b.push(' ');
            b.push_str(l.trim());
        } else {
            if let Some(prev) = bullet.take() {
                rich_line(ui, &prev, "•  ");
            }
            if l.trim().is_empty() {
                flush(ui, &mut para);
            } else if let Some(h) = l.strip_prefix("### ") {
                flush(ui, &mut para);
                ui.label(RichText::new(h).strong());
            } else {
                para.push(' ');
                para.push_str(l.trim());
            }
        }
    }
    if let Some(prev) = bullet.take() {
        rich_line(ui, &prev, "•  ");
    }
    flush(ui, &mut para);
}

/// One paragraph or bullet as a single wrapped text: `` `code` `` and
/// `*emphasis*` spans.
fn rich_line(ui: &mut Ui, text: &str, prefix: &str) {
    use egui::text::{LayoutJob, TextFormat};
    let v = ui.visuals();
    let body = FontId::proportional(14.0);
    let plain = TextFormat::simple(body.clone(), v.text_color());
    let italic = TextFormat {
        italics: true,
        ..plain.clone()
    };
    let code = TextFormat {
        font_id: FontId::monospace(13.0),
        background: v.code_bg_color,
        ..plain.clone()
    };
    let mut job = LayoutJob::default();
    job.append(prefix, 0.0, plain.clone());
    for (k, part) in text.split('`').enumerate() {
        if k % 2 == 1 {
            job.append(part, 0.0, code.clone());
            continue;
        }
        for (j, p) in part.split('*').enumerate() {
            if !p.is_empty() {
                job.append(
                    p,
                    0.0,
                    if j % 2 == 1 {
                        italic.clone()
                    } else {
                        plain.clone()
                    },
                );
            }
        }
    }
    job.wrap.max_width = ui.available_width();
    ui.label(job);
}

/// Draws one rendered page scaled to `height` points.
fn draw_preview(ui: &mut Ui, r: &Rendered, height: f32) {
    let g = &r.geom;
    let scale = height / g.height;
    let size = Vec2::new(g.width * scale, height);
    let (rect, _) = ui.allocate_exact_size(size + Vec2::splat(6.0), egui::Sense::hover());
    let page = Rect::from_min_size(rect.min, size);
    let p = ui.painter_at(rect);
    p.rect_filled(
        page.translate(Vec2::splat(3.0)),
        0.0,
        Color32::from_black_alpha(60),
    );
    p.rect_filled(page, 0.0, Color32::WHITE);
    p.rect_stroke(
        page,
        0.0,
        Stroke::new(1.0, Color32::GRAY),
        egui::StrokeKind::Inside,
    );
    let Some((pg, footer)) = r.pages.first() else {
        return;
    };
    let font = FontId::monospace((g.font * scale).max(1.0));
    let at = |x: f32, y: f32| Pos2::new(page.min.x + x * scale, page.min.y + y * scale);
    // Text is drawn by cells so it lines up whatever the font's advance.
    let text = |x: f32, y: f32, c: Color32, s: &str| {
        if g.font * scale < 3.0 {
            // Too small to read: a grey bar per run.
            let w = s.chars().count() as f32 * g.char_w;
            p.rect_filled(
                Rect::from_min_size(
                    at(x, y - 0.6 * g.font),
                    Vec2::new(w * scale, 0.6 * g.font * scale),
                ),
                0.0,
                c.gamma_multiply(0.5),
            );
            return;
        }
        for (k, ch) in s.chars().enumerate() {
            if ch != ' ' {
                p.text(
                    at(x + k as f32 * g.char_w, y),
                    Align2::LEFT_BOTTOM,
                    ch,
                    font.clone(),
                    c,
                );
            }
        }
    };
    if r.opts.header {
        let (l, rr) = &r.header;
        let y = g.margin + 0.8 * g.line_h;
        text(g.margin, y, print::GRAY, l);
        let w = rr.chars().count() as f32 * g.char_w;
        text(g.width - g.margin - w, y, print::GRAY, rr);
        let ly = g.margin + 1.4 * g.line_h;
        p.line_segment(
            [at(g.margin, ly), at(g.width - g.margin, ly)],
            Stroke::new(0.5, Color32::GRAY),
        );
    }
    let body = g.body_top(&r.opts);
    let x0 = g.margin + r.gutter as f32 * g.char_w;
    for (i, row) in pg.rows.iter().enumerate() {
        let y = body + (i as f32 + 0.9) * g.line_h;
        if let Some(n) = row.number {
            text(g.margin, y, print::GRAY, &r.number(n));
        }
        for run in &row.runs {
            text(
                x0 + run.col as f32 * g.char_w,
                y,
                r.ink(run.kind),
                &run.text,
            );
        }
    }
    if r.opts.footer {
        let w = footer.chars().count() as f32 * g.char_w;
        text(
            (g.width - w) / 2.0,
            g.height - g.margin - 0.2 * g.line_h,
            print::GRAY,
            footer,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every command id the built-in help mentions exists (the ones only
    /// registered on Windows are accepted on every platform).
    #[test]
    fn help_mentions_real_commands() {
        let r = super::super::app_commands::build_registry();
        for id in winhelp::mentioned_ids(winhelp::HELP_MD) {
            if id == "window.tray" && !cfg!(windows) {
                continue;
            }
            assert!(r.get(id).is_some(), "docs/help.md cita {id}, que no existe");
        }
    }

    /// The help says that macros' COM objects can reach the network, as
    /// in EmEditor.
    #[test]
    fn help_documents_com_network_access() {
        let h = winhelp::HELP_MD;
        assert!(h.contains("ActiveXObject"));
        assert!(h.contains("WinHttp") && h.contains("XMLHTTP"));
        assert!(h.contains("red"));
    }
}
