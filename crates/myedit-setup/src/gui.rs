//! The installer / uninstaller window.

use eframe::egui::{self, RichText, Ui, ViewportCommand};
use myedit_shell::assoc::{self, DEFAULT_EXTS, KNOWN_EXTS};

use crate::install;
use crate::{config_dirs, options, Args};

enum Page {
    Options,
    Done(Result<String, String>),
    ConfirmUninstall,
}

struct Setup {
    args: Args,
    me: Vec<u8>,
    version: Option<String>,
    installed: Option<String>,
    page: Page,
    exts: Vec<(String, bool)>,
    make_default: bool,
    context_menu: bool,
    uri: bool,
    desktop: bool,
    start_menu: bool,
    launch: bool,
    remove_settings: bool,
}

pub fn run(args: Args) -> Result<(), String> {
    let me_path = std::env::current_exe().map_err(|e| e.to_string())?;
    let me = std::fs::read(&me_path).map_err(|e| e.to_string())?;
    let version = install::payload(&me)?.map(|p| p.version);
    let opts = options(&args)?;
    let r = &opts.roots;
    let current = assoc::associated_exts(r);
    let first = assoc::install_location(r).is_none();
    let exts = KNOWN_EXTS
        .iter()
        .map(|e| {
            let on = if first {
                DEFAULT_EXTS.contains(e)
            } else {
                current.iter().any(|c| c == e)
            };
            (e.to_string(), on)
        })
        .collect();
    let page = if args.uninstall || version.is_none() {
        Page::ConfirmUninstall
    } else {
        Page::Options
    };
    let s = Setup {
        installed: assoc::installed_version(r),
        make_default: current.iter().any(|e| assoc::ext_state(r, e).default),
        context_menu: first || assoc::context_menu(r),
        uri: first || assoc::uri_scheme(r),
        desktop: false,
        start_menu: true,
        launch: true,
        remove_settings: false,
        args,
        me,
        version,
        page,
        exts,
    };
    let title = if matches!(s.page, Page::ConfirmUninstall) {
        "Desinstalar My Edit"
    } else {
        "Instalar My Edit"
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(title)
            .with_inner_size([620.0, 560.0])
            .with_resizable(false)
            // The title row is drawn in the window's own colours.
            .with_decorations(false),
        ..Default::default()
    };
    eframe::run_native(
        title,
        options,
        Box::new(move |_| Ok(Box::new(Window(s, title)))),
    )
    .map_err(|e| e.to_string())
}

impl Setup {
    fn do_install(&mut self) -> Result<String, String> {
        let mut a = std::mem::take(&mut self.args);
        a.exts = Some(
            self.exts
                .iter()
                .filter(|e| e.1)
                .map(|e| e.0.clone())
                .collect(),
        );
        a.make_default = self.make_default;
        a.context_menu = self.context_menu;
        a.uri = self.uri;
        a.desktop = self.desktop;
        a.no_start_menu = !self.start_menu;
        let opts = options(&a);
        self.args = a;
        let opts = opts?;
        let p = install::payload(&self.me)?.ok_or("sin programa que instalar")?;
        let msg = install::install(&opts, &p, &self.me[..p.stub_len])?;
        if self.launch {
            let _ = std::process::Command::new(opts.dir.join(install::EXE_NAME)).spawn();
        }
        Ok(msg)
    }

    fn do_uninstall(&mut self) -> Result<String, String> {
        self.args.uninstall = true;
        let opts = options(&self.args)?;
        let me = std::env::current_exe().ok();
        let left = install::uninstall(&opts, me.as_deref(), self.remove_settings, &config_dirs())?;
        if let Some(f) = left.self_delete {
            install::schedule_self_delete(&f);
        }
        Ok("My Edit se ha desinstalado.".into())
    }

    fn options_page(&mut self, ui: &mut Ui) {
        let v = self.version.clone().unwrap_or_default();
        ui.heading(format!("My Edit {v}"));
        let dir = options(&self.args)
            .map(|o| o.dir.display().to_string())
            .unwrap_or_default();
        ui.label(format!(
            "Se instalará para tu usuario en {dir} (sin permisos de administrador)."
        ));
        if let Some(i) = &self.installed {
            ui.label(
                RichText::new(format!("Ya está instalada la versión {i}: se actualizará.")).weak(),
            );
        }
        ui.separator();
        ui.label(RichText::new("Abrir estos tipos de archivo con My Edit").strong());
        egui::ScrollArea::vertical()
            .max_height(150.0)
            .show(ui, |ui| {
                egui::Grid::new("exts").show(ui, |ui| {
                    for (i, (e, on)) in self.exts.iter_mut().enumerate() {
                        ui.checkbox(on, format!(".{e}"));
                        if i % 6 == 5 {
                            ui.end_row();
                        }
                    }
                });
            });
        ui.horizontal(|ui| {
            if ui.small_button("Todas").clicked() {
                self.exts.iter_mut().for_each(|e| e.1 = true);
            }
            if ui.small_button("Ninguna").clicked() {
                self.exts.iter_mut().for_each(|e| e.1 = false);
            }
            if ui.small_button("Recomendadas").clicked() {
                self.exts
                    .iter_mut()
                    .for_each(|e| e.1 = DEFAULT_EXTS.contains(&e.0.as_str()));
            }
        });
        ui.checkbox(
            &mut self.make_default,
            "Hacer de My Edit el programa predeterminado para ellas",
        )
        .on_hover_text("Si antes elegiste otro programa en «Abrir con», Windows puede seguir usándolo hasta que lo cambies allí.");
        ui.separator();
        ui.checkbox(
            &mut self.context_menu,
            "Añadir «Abrir con My Edit» al menú contextual de los archivos",
        );
        ui.checkbox(
            &mut self.uri,
            "Abrir los enlaces myedit:// (archivo y línea) con My Edit",
        );
        ui.checkbox(&mut self.start_menu, "Acceso directo en el menú Inicio");
        ui.checkbox(&mut self.desktop, "Acceso directo en el escritorio");
        ui.checkbox(&mut self.launch, "Abrir My Edit al terminar");
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.button(RichText::new("Instalar").strong()).clicked() {
                let r = self.do_install();
                self.page = Page::Done(r);
            }
            if ui.button("Cancelar").clicked() {
                ui.ctx().send_viewport_cmd(ViewportCommand::Close);
            }
        });
        ui.label(
            RichText::new(
                "Las actualizaciones posteriores las instala My Edit solo (Ayuda › Buscar actualizaciones).",
            )
            .small()
            .weak(),
        );
    }

    fn uninstall_page(&mut self, ui: &mut Ui) {
        ui.heading("Desinstalar My Edit");
        let dir = options(&self.args)
            .map(|o| o.dir.display().to_string())
            .unwrap_or_default();
        ui.label(format!(
            "Se borrará My Edit de {dir}, sus accesos directos y sus asociaciones de archivos."
        ));
        ui.checkbox(
            &mut self.remove_settings,
            "Borrar también la configuración, las sesiones y los datos de recuperación",
        );
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.button(RichText::new("Desinstalar").strong()).clicked() {
                let r = self.do_uninstall();
                self.page = Page::Done(r);
            }
            if ui.button("Cancelar").clicked() {
                ui.ctx().send_viewport_cmd(ViewportCommand::Close);
            }
        });
    }
}

/// The title row: title, drag to move, close button (red on hover).
fn title_row(ui: &mut Ui, title: &str) {
    let full = ui.max_rect();
    let close = egui::Rect::from_min_max(egui::pos2(full.max.x - 46.0, full.min.y), full.max);
    let drag = egui::Rect::from_min_max(full.min, egui::pos2(close.min.x, full.max.y));
    let r = ui.interact(drag, egui::Id::unique("setup-drag"), egui::Sense::drag());
    if r.drag_started_by(egui::PointerButton::Primary) {
        ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
    }
    ui.painter().text(
        egui::pos2(full.min.x + 12.0, full.center().y),
        egui::Align2::LEFT_CENTER,
        title,
        egui::FontId::proportional(13.0),
        ui.visuals().text_color(),
    );
    let r = ui.interact(close, egui::Id::unique("setup-close"), egui::Sense::click());
    let mut fg = ui.visuals().text_color();
    if r.hovered() {
        ui.painter()
            .rect_filled(close, 0.0, egui::Color32::from_rgb(0xC4, 0x2B, 0x1C));
        fg = egui::Color32::WHITE;
    }
    let c = close.center();
    let s = egui::Stroke::new(1.0, fg);
    ui.painter()
        .line_segment([c + egui::vec2(-5.0, -5.0), c + egui::vec2(5.0, 5.0)], s);
    ui.painter()
        .line_segment([c + egui::vec2(-5.0, 5.0), c + egui::vec2(5.0, -5.0)], s);
    if r.on_hover_text("Cerrar").clicked() {
        ui.ctx().send_viewport_cmd(ViewportCommand::Close);
    }
    ui.allocate_rect(full, egui::Sense::hover());
}

/// The setup page under its title row.
struct Window(Setup, &'static str);

impl eframe::App for Window {
    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        egui::Panel::top("title")
            .exact_size(32.0)
            .show(ui, |ui| title_row(ui, self.1));
        self.0.ui(ui, frame);
    }
}

impl Setup {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ui, |ui| match &self.page {
            Page::Options => self.options_page(ui),
            Page::ConfirmUninstall => self.uninstall_page(ui),
            Page::Done(r) => {
                match r {
                    Ok(m) => {
                        ui.heading("Hecho");
                        ui.label(m);
                    }
                    Err(e) => {
                        ui.heading("No se ha podido terminar");
                        ui.colored_label(ui.visuals().error_fg_color, e);
                    }
                }
                ui.add_space(8.0);
                if ui.button("Cerrar").clicked() {
                    ui.ctx().send_viewport_cmd(ViewportCommand::Close);
                }
            }
        });
    }
}
