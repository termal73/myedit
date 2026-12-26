//! Commands of the file / session / app-level features (child module of
//! `app`), registered from `app_commands::build_registry`:
//!
//! * Archivo: nuevo y pegar, plantillas, abrir como solo lectura, carpetas
//!   recientes, reabrir pestaña cerrada (Ctrl+Shift+T), guardar todo, volver
//!   a abrir / convertir codificación, fin de línea, renombrar, verificar,
//!   solo lectura, propiedades, ruta y carpeta, espacios de trabajo, cerrar
//!   variantes.
//! * Editar: historial del portapapeles (Ctrl+Shift+V), variantes de pegar,
//!   historial de deshacer, repetir, Insertar (F5 fecha y hora...).
//! * Herramientas: Preferencias (Ctrl+,), buscar ajustes, herramientas
//!   externas, importar / exportar / restablecer ajustes.
//! * Ventana: fijar, mover y ordenar pestañas.

use std::path::{Path, PathBuf};

use eframe::egui::{Context, RichText, Ui};
use myedit_core::LineEnding;

use super::app_commands::AppRegistry;
use super::ws_app::{reveal_in_file_manager, CloseWhich, PasteMode, TabSort};
use super::ws_ui::{Prefs, WsDialog};
use super::{Dialog, MyEditApp};
use crate::commands::{Command, Menu, Scope};
use crate::i18n::tr;
use crate::insert;
use crate::ws_settings::{toggle_pin, MAX_RECENT_FOLDERS};

fn cmd(
    id: &'static str,
    name: &'static str,
    category: Menu,
    run: fn(&mut MyEditApp, &Context),
) -> Command<MyEditApp> {
    Command::new(id, name, category, run)
}

fn has_path(a: &MyEditApp) -> Result<(), &'static str> {
    if a.tabs[a.active].doc.path().is_some() {
        Ok(())
    } else {
        Err("El documento no tiene archivo")
    }
}

fn editable(a: &MyEditApp) -> Result<(), &'static str> {
    let t = &a.tabs[a.active];
    let replacing = a.replace_job.as_ref().is_some_and(|j| j.tab == t.id);
    match t.lock_reason(replacing) {
        Some(r) => Err(r),
        None => Ok(()),
    }
}

fn ws_dialog(a: &mut MyEditApp, d: WsDialog) {
    a.dialog = Some(Dialog::Workspace(d));
}

const PATH_MENU: &str = "Ruta y carpeta";
const EOL_MENU: &str = "Fin de línea";
const WS_MENU: &str = "Espacios de trabajo";
const INSERT_MENU: &str = "Insertar";
const PASTE_MENU: &str = "Pegado especial";
const SORT_MENU: &str = "Ordenar pestañas";

pub(super) fn register(r: &mut AppRegistry) {
    register_file(r);
    register_edit(r);
    register_tools(r);
    register_window(r);
}

fn register_file(r: &mut AppRegistry) {
    let m = Menu::Archivo;
    r.add(
        cmd("file.new_paste", "Nuevo y pegar", m, |a, ctx| {
            a.request_paste(ctx, PasteMode::NewTab)
        })
        .menu(10),
    );
    r.add_widget(m, Some("Nuevo desde plantilla"), 10, draw_templates);
    r.add(
        cmd(
            "file.open_read_only",
            "Abrir como solo lectura…",
            m,
            |a, _| {
                let mut d = rfd::FileDialog::new().set_title("Abrir como solo lectura");
                if let Some(dir) = a.tabs[a.active].doc.path().and_then(Path::parent) {
                    d = d.set_directory(dir);
                }
                for f in d.pick_files().unwrap_or_default() {
                    if a.open_path_with(f, None) {
                        a.tabs[a.active].ws.read_only = true;
                    }
                }
            },
        )
        .menu(10),
    );
    // In "Abrir recientes" (menu_layout.rs keeps Archivo short).
    r.add_widget(m, Some("Abrir recientes"), 11, draw_recent_folders);
    r.add(
        cmd(
            "file.reopen_closed",
            "Reabrir pestaña cerrada",
            m,
            |a, _| a.reopen_closed(None),
        )
        .keys(&["Ctrl+Shift+T"])
        .enabled(|a| {
            if a.ws.closed.is_empty() {
                Err("No hay pestañas cerradas")
            } else {
                Ok(())
            }
        })
        .menu(10),
    );
    r.add_widget(m, Some("Abrir recientes"), 12, draw_closed);
    r.add(
        cmd("file.save_all", "Guardar todo", m, |a, _| a.save_all())
            .keys(&["Ctrl+Alt+S"])
            .enabled(|a| {
                if a.tabs.iter().any(|t| t.doc.is_dirty()) {
                    Ok(())
                } else {
                    Err("No hay cambios sin guardar")
                }
            })
            .menu(20),
    );
    r.add(
        cmd(
            "file.save_with_encoding",
            "Guardar con codificación…",
            m,
            |a, _| a.show_save_as(a.active, false),
        )
        .menu(20),
    );
    r.add_widget(
        m,
        Some("Volver a abrir con codificación"),
        21,
        draw_reopen_encoding,
    );
    r.add_widget(
        m,
        Some("Convertir codificación (al guardar)"),
        21,
        draw_convert_encoding,
    );
    for (id, name, le) in [
        (
            "file.eol.crlf",
            "Convertir fin de línea a CRLF (Windows)",
            LineEnding::CrLf,
        ),
        (
            "file.eol.lf",
            "Convertir fin de línea a LF (Unix)",
            LineEnding::Lf,
        ),
        (
            "file.eol.cr",
            "Convertir fin de línea a CR (Mac clásico)",
            LineEnding::Cr,
        ),
    ] {
        fn run(a: &mut MyEditApp, _: &Context, i: usize) {
            let le = [LineEnding::CrLf, LineEnding::Lf, LineEnding::Cr][i];
            a.convert_eol(le);
        }
        let i = match le {
            LineEnding::CrLf => 0,
            LineEnding::Lf => 1,
            LineEnding::Cr => 2,
        };
        r.add(
            Command::with_arg(id, name, m, run, i)
                .enabled(editable)
                .radio(match le {
                    LineEnding::CrLf => |a: &MyEditApp| a.tabs[a.active].doc.line_ending() == LineEnding::CrLf,
                    LineEnding::Lf => |a: &MyEditApp| a.tabs[a.active].doc.line_ending() == LineEnding::Lf,
                    LineEnding::Cr => |a: &MyEditApp| a.tabs[a.active].doc.line_ending() == LineEnding::Cr,
                })
                .tooltip("Convierte todos los finales de línea del documento en un solo paso de deshacer")
                .menu(21)
                .submenu(EOL_MENU),
        );
    }
    r.add(
        cmd(
            "file.eol.cancel",
            "Cancelar la conversión de fin de línea",
            m,
            |a, _| {
                if let Some(j) = &a.ws.eol_job {
                    j.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            },
        )
        .enabled(|a| {
            if a.ws.eol_job.is_some() {
                Ok(())
            } else {
                Err("No hay ninguna conversión en curso")
            }
        }),
    );
    r.add(
        cmd("file.rename", "Renombrar…", m, |a, _| {
            let t = &a.tabs[a.active];
            let d = WsDialog::Rename {
                tab: t.id,
                name: t.title(),
                error: None,
                focus: true,
            };
            ws_dialog(a, d);
        })
        .enabled(has_path)
        .menu(22),
    );
    r.add(
        cmd(
            "file.verify",
            "Verificar con el archivo en disco (SHA-256)",
            m,
            |a, _| a.start_verify(),
        )
        .enabled(has_path)
        .menu(22),
    );
    r.add(
        cmd("file.read_only", "Solo lectura", m, |a, _| {
            a.toggle_read_only(a.active)
        })
        .checked(|a| a.tabs[a.active].ws.read_only)
        .menu(25),
    );
    r.add(
        cmd(
            "file.properties",
            "Propiedades del archivo…",
            m,
            |a, _| {
                let id = a.tabs[a.active].id;
                ws_dialog(a, WsDialog::Properties { tab: id });
            },
        )
        .menu(25),
    );
    r.add(
        cmd("file.copy_path", "Copiar ruta completa", m, |a, ctx| {
            if let Some(p) = a.tabs[a.active].doc.path() {
                ctx.copy_text(p.display().to_string());
            }
        })
        .enabled(has_path)
        .menu(25)
        .submenu(PATH_MENU),
    );
    r.add(
        cmd(
            "file.copy_name",
            "Copiar nombre del archivo",
            m,
            |a, ctx| ctx.copy_text(a.tabs[a.active].title()),
        )
        .menu(25)
        .submenu(PATH_MENU),
    );
    r.add(
        cmd("file.copy_dir", "Copiar carpeta", m, |a, ctx| {
            if let Some(d) = a.tabs[a.active].doc.path().and_then(Path::parent) {
                ctx.copy_text(d.display().to_string());
            }
        })
        .enabled(has_path)
        .menu(25)
        .submenu(PATH_MENU),
    );
    r.add(
        cmd("file.reveal", "Abrir carpeta contenedora", m, |a, _| {
            if let Some(p) = a.tabs[a.active].doc.path().map(Path::to_path_buf) {
                if let Err(e) = reveal_in_file_manager(&p) {
                    a.errors
                        .push_back(format!("No se pudo abrir la carpeta:\n{e}"));
                }
            }
        })
        .keys(&["Alt+Shift+E"])
        .enabled(has_path)
        .menu(25)
        .submenu(PATH_MENU),
    );
    r.add(
        cmd("file.terminal", "Abrir terminal aquí", m, |a, _| {
            if let Some(d) = a.tabs[a.active]
                .doc
                .path()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
            {
                if let Err(e) = super::ws_app::open_terminal(&d) {
                    a.errors
                        .push_back(format!("No se pudo abrir el terminal:\n{e}"));
                }
            }
        })
        .enabled(has_path)
        .menu(25)
        .submenu(PATH_MENU),
    );
    r.add(
        cmd(
            "workspace.save",
            "Guardar espacio de trabajo…",
            m,
            |a, _| {
                if let Some(p) = rfd::FileDialog::new()
                    .set_title("Guardar espacio de trabajo")
                    .set_file_name("trabajo.myedit-ws")
                    .add_filter("Espacio de trabajo de My Edit", &["myedit-ws"])
                    .save_file()
                {
                    a.save_workspace(&p);
                }
            },
        )
        .menu(28)
        .submenu(WS_MENU),
    );
    r.add(
        cmd(
            "workspace.open",
            "Abrir espacio de trabajo…",
            m,
            |a, _| {
                if let Some(p) = rfd::FileDialog::new()
                    .set_title("Abrir espacio de trabajo")
                    .add_filter("Espacio de trabajo de My Edit", &["myedit-ws"])
                    .add_filter("Todos los archivos", &["*"])
                    .pick_file()
                {
                    a.open_workspace(&p);
                }
            },
        )
        .menu(28)
        .submenu(WS_MENU),
    );
    r.add_widget(m, Some(WS_MENU), 29, draw_recent_workspaces);
    r.add(
        cmd("file.save_close", "Guardar y cerrar", m, |a, _| {
            let i = a.active;
            if a.tabs[i].doc.is_dirty() {
                a.save_tab(i, true);
            } else {
                // Recovered changes still pending: asks.
                a.request_close(i);
            }
        })
        .menu(30),
    );
    fn close_variant(a: &mut MyEditApp, w: CloseWhich) {
        let ids = a.tabs_to_close(a.active, w);
        a.queue_close(ids);
    }
    r.add(
        cmd("file.close_all", "Cerrar todas", m, |a, _| {
            close_variant(a, CloseWhich::All)
        })
        .keys(&["Ctrl+Shift+W"])
        .tooltip("Las pestañas fijadas se quedan abiertas")
        .menu(30),
    );
    r.add(
        cmd("file.close_others", "Cerrar las demás", m, |a, _| {
            close_variant(a, CloseWhich::Others)
        })
        .menu(30),
    );
    r.add(
        cmd(
            "file.close_unmodified",
            "Cerrar las que no tienen cambios",
            m,
            |a, _| close_variant(a, CloseWhich::Unmodified),
        )
        .menu(30),
    );
}

fn register_edit(r: &mut AppRegistry) {
    let m = Menu::Editar;
    r.add(
        cmd(
            "edit.undo_history",
            "Historial de deshacer…",
            m,
            |a, _| ws_dialog(a, WsDialog::UndoHistory),
        )
        .menu(10),
    );
    r.add(
        cmd(
            "edit.repeat_last",
            "Repetir el último comando",
            m,
            |a, ctx| match a.ws.repeatable {
                Some(id) => {
                    let _ = a.run_command(ctx, id);
                }
                None => a.set_message("Todavía no se ha ejecutado ningún comando que repetir"),
            },
        )
        .keys(&["Ctrl+Shift+G"])
        .menu(10),
    );
    r.add(
        cmd("edit.repeat_n", "Repetir acción N veces…", m, |a, _| {
            ws_dialog(
                a,
                WsDialog::RepeatCommand {
                    count: "2".into(),
                    error: None,
                },
            )
        })
        .menu(10),
    );
    r.add(
        cmd(
            "edit.paste_history",
            "Historial del portapapeles…",
            m,
            |a, _| ws_dialog(a, WsDialog::ClipHistory { sel: 0 }),
        )
        .keys(&["Ctrl+Shift+V"])
        .menu(20),
    );
    r.add(
        cmd(
            "edit.paste_quoted",
            "Pegar entre comillas (> )",
            m,
            |a, ctx| a.request_paste(ctx, PasteMode::Quoted),
        )
        .scope(Scope::Editor)
        .enabled(editable)
        .menu(20)
        .submenu(PASTE_MENU),
    );
    r.add(
        cmd(
            "edit.paste_single_line",
            "Pegar como una sola línea",
            m,
            |a, ctx| a.request_paste(ctx, PasteMode::SingleLine),
        )
        .scope(Scope::Editor)
        .enabled(editable)
        .menu(20)
        .submenu(PASTE_MENU),
    );
    r.add(
        cmd("edit.auto_copy", "Copiar al seleccionar", m, |a, ctx| {
            a.settings.workspace.auto_copy = !a.settings.workspace.auto_copy;
            a.mark_settings(ctx.input(|i| i.time));
        })
        .checked(|a| a.settings.workspace.auto_copy)
        .menu(20)
        .submenu(PASTE_MENU),
    );
    // Insertar
    let ins = |id, name, run| {
        cmd(id, name, m, run)
            .scope(Scope::Editor)
            .enabled(editable)
            .menu(35)
            .submenu(INSERT_MENU)
    };
    r.add(
        ins("insert.datetime", "Fecha y hora", |a, _| {
            let t = insert::now_local();
            let s = insert::format_date(&a.settings.workspace.date_format, &t);
            a.insert_text(&s);
        })
        .keys(&["F5"]),
    );
    r.add_widget(m, Some(INSERT_MENU), 35, draw_date_presets);
    r.add(ins("insert.file_name", "Nombre del archivo", |a, _| {
        let n = a.tabs[a.active].title();
        a.insert_text(&n);
    }));
    r.add(ins(
        "insert.file_path",
        "Ruta completa del archivo",
        |a, _| match a.tabs[a.active].doc.path().map(|p| p.display().to_string()) {
            Some(p) => a.insert_text(&p),
            None => a.set_message("El documento no tiene archivo"),
        },
    ));
    r.add(ins("insert.uuid", "GUID / UUID", |a, _| {
        let u = insert::uuid_v4();
        a.insert_text(&u);
    }));
    r.add(ins(
        "insert.char_code",
        "Carácter por código…",
        |a, _| {
            ws_dialog(
                a,
                WsDialog::CodePoint {
                    input: String::new(),
                    error: None,
                    focus: true,
                },
            )
        },
    ));
    r.add(ins("insert.sequence", "Secuencia numérica…", |a, _| {
        ws_dialog(
            a,
            WsDialog::Sequence {
                start: "1".into(),
                step: "1".into(),
                width: "0".into(),
                suffix: String::new(),
                count: "10".into(),
                error: None,
            },
        )
    }));
    r.add(ins("insert.repeat", "Texto repetido…", |a, _| {
        ws_dialog(
            a,
            WsDialog::RepeatText {
                text: String::new(),
                count: "3".into(),
                newline: false,
                error: None,
            },
        )
    }));
    r.add(ins("insert.file", "Archivo…", |a, _| {
        if let Some(p) = rfd::FileDialog::new()
            .set_title("Insertar archivo")
            .pick_file()
        {
            a.insert_file(&p);
        }
    }));
}

fn register_tools(r: &mut AppRegistry) {
    let m = Menu::Herramientas;
    r.add(
        cmd("tools.preferences", "Preferencias…", m, |a, _| {
            ws_dialog(a, WsDialog::Prefs(Prefs::default()))
        })
        .keys(&["Ctrl+Comma"])
        .menu(30),
    );
    r.add(
        cmd(
            "tools.search_settings",
            "Buscar en las preferencias…",
            m,
            |a, _| {
                ws_dialog(
                    a,
                    WsDialog::Prefs(Prefs {
                        focus_search: true,
                        ..Default::default()
                    }),
                )
            },
        )
        .keys(&["Ctrl+Shift+O"])
        .menu(30),
    );
    r.add(
        cmd("tools.external", "Herramientas externas…", m, |a, _| {
            ws_dialog(a, WsDialog::Tools)
        })
        .menu(40),
    );
    r.add_widget(m, Some("Ejecutar herramienta externa"), 40, draw_tools);
    const SETTINGS_MENU: &str = "Ajustes";
    r.add(
        cmd("tools.export_settings", "Exportar ajustes…", m, |a, _| {
            a.export_settings()
        })
        .menu(45)
        .submenu(SETTINGS_MENU),
    );
    r.add(
        cmd("tools.import_settings", "Importar ajustes…", m, |a, _| {
            a.import_settings()
        })
        .menu(45)
        .submenu(SETTINGS_MENU),
    );
    r.add(
        cmd(
            "tools.reset_settings",
            "Restablecer todos los ajustes…",
            m,
            |a, _| ws_dialog(a, WsDialog::ConfirmReset),
        )
        .menu(45)
        .submenu(SETTINGS_MENU),
    );
}

fn register_window(r: &mut AppRegistry) {
    let m = Menu::Ventana;
    r.add(
        cmd("window.pin_tab", "Fijar pestaña", m, |a, _| {
            a.toggle_pin(a.active)
        })
        .checked(|a| a.tabs[a.active].ws.pinned)
        .menu(15),
    );
    r.add(
        cmd(
            "window.move_tab_left",
            "Mover pestaña a la izquierda",
            m,
            |a, _| {
                if a.active > 0 {
                    a.move_tab(a.active, a.active - 1);
                }
            },
        )
        .menu(15),
    );
    r.add(
        cmd(
            "window.move_tab_right",
            "Mover pestaña a la derecha",
            m,
            |a, _| {
                if a.active + 1 < a.tabs.len() {
                    a.move_tab(a.active, a.active + 1);
                }
            },
        )
        .menu(15),
    );
    for (id, name, by) in [
        (
            "window.sort_tabs.name",
            "Ordenar pestañas por nombre",
            TabSort::Name,
        ),
        (
            "window.sort_tabs.type",
            "Ordenar pestañas por tipo",
            TabSort::Type,
        ),
        (
            "window.sort_tabs.modified",
            "Ordenar pestañas por fecha de modificación",
            TabSort::Modified,
        ),
        (
            "window.sort_tabs.path",
            "Ordenar pestañas por ruta",
            TabSort::Path,
        ),
    ] {
        fn run(a: &mut MyEditApp, _: &Context, i: usize) {
            let by = [
                TabSort::Name,
                TabSort::Type,
                TabSort::Modified,
                TabSort::Path,
            ][i];
            a.sort_tabs(by);
        }
        let i = by as usize;
        r.add(
            Command::with_arg(id, name, m, run, i)
                .menu(16)
                .submenu(SORT_MENU),
        );
    }
}

// ----------------------------------------------------------------------
// Menu widgets
// ----------------------------------------------------------------------

/// "Abrir recientes" (registered in app_commands): pinned files first;
/// right click to pin, unpin or remove an entry.
pub(super) fn draw_recent_files(a: &mut MyEditApp, ui: &mut Ui) {
    let pinned = a.settings.workspace.pinned_files.clone();
    let recent = a.settings.recent.clone();
    if pinned.is_empty() && recent.is_empty() {
        ui.label(RichText::new("(vacío)").weak());
    }
    let mut open = None;
    let mut pin = None;
    let mut remove = None;
    let mut reveal = None;
    for (p, is_pinned) in pinned
        .iter()
        .map(|p| (p, true))
        .chain(recent.iter().map(|p| (p, false)))
    {
        let label = if is_pinned {
            format!("📌 {}", p.display())
        } else {
            p.display().to_string()
        };
        let r = ui.button(label);
        if r.clicked() {
            open = Some(p.clone());
        }
        r.context_menu(|ui| {
            if ui
                .button(if is_pinned {
                    "Desfijar"
                } else {
                    "Fijar en la lista"
                })
                .clicked()
            {
                pin = Some(p.clone());
                ui.close();
            }
            if ui.button("Quitar de la lista").clicked() {
                remove = Some(p.clone());
                ui.close();
            }
            if ui.button("Abrir carpeta contenedora").clicked() {
                reveal = Some(p.clone());
                ui.close();
            }
        });
    }
    if !recent.is_empty() {
        ui.separator();
        if ui
            .button("Borrar la lista")
            .on_hover_text("Los fijados se conservan")
            .clicked()
        {
            a.settings.recent.clear();
            a.settings.save();
        }
    }
    ui.label(RichText::new("Clic derecho: fijar o quitar").small().weak());
    if let Some(p) = pin {
        let ws = &mut a.settings.workspace;
        toggle_pin(
            &mut a.settings.recent,
            &mut ws.pinned_files,
            &p,
            crate::settings::MAX_RECENT,
        );
        a.settings.save();
    }
    if let Some(p) = remove {
        a.settings.recent.retain(|x| *x != p);
        a.settings.workspace.pinned_files.retain(|x| *x != p);
        a.settings.save();
    }
    if let Some(p) = reveal {
        let _ = reveal_in_file_manager(&p);
    }
    if let Some(p) = open {
        a.open_path(p);
    }
}

fn draw_recent_folders(a: &mut MyEditApp, ui: &mut Ui) {
    ui.label(RichText::new(tr("Carpetas recientes")).small().weak());
    let ws = &a.settings.workspace;
    let pinned = ws.pinned_folders.clone();
    let recent = ws.recent_folders.clone();
    if pinned.is_empty() && recent.is_empty() {
        ui.label(RichText::new("(vacío)").weak());
    }
    let mut open = None;
    let mut pin = None;
    let mut remove = None;
    for (p, is_pinned) in pinned
        .iter()
        .map(|p| (p, true))
        .chain(recent.iter().map(|p| (p, false)))
    {
        let label = if is_pinned {
            format!("📌 {}", p.display())
        } else {
            p.display().to_string()
        };
        let r = ui
            .button(label)
            .on_hover_text("Abrir un archivo de esta carpeta");
        if r.clicked() {
            open = Some(p.clone());
        }
        r.context_menu(|ui| {
            if ui
                .button(if is_pinned {
                    "Desfijar"
                } else {
                    "Fijar en la lista"
                })
                .clicked()
            {
                pin = Some(p.clone());
                ui.close();
            }
            if ui.button("Quitar de la lista").clicked() {
                remove = Some(p.clone());
                ui.close();
            }
        });
    }
    if !recent.is_empty() {
        ui.separator();
        if ui.button("Borrar la lista").clicked() {
            a.settings.workspace.recent_folders.clear();
            a.settings.save();
        }
    }
    let ws = &mut a.settings.workspace;
    if let Some(p) = pin {
        toggle_pin(
            &mut ws.recent_folders,
            &mut ws.pinned_folders,
            &p,
            MAX_RECENT_FOLDERS,
        );
        a.settings.save();
    } else if let Some(p) = remove {
        ws.recent_folders.retain(|x| *x != p);
        ws.pinned_folders.retain(|x| *x != p);
        a.settings.save();
    }
    if let Some(dir) = open {
        ui.close();
        if let Some(files) = rfd::FileDialog::new()
            .set_title("Abrir")
            .set_directory(&dir)
            .pick_files()
        {
            for f in files {
                a.open_path(f);
            }
        }
    }
}

fn draw_closed(a: &mut MyEditApp, ui: &mut Ui) {
    ui.label(
        RichText::new(tr("Pestañas cerradas recientemente"))
            .small()
            .weak(),
    );
    if a.ws.closed.is_empty() {
        ui.label(RichText::new("(ninguna)").weak());
    }
    let mut reopen = None;
    for (i, c) in a.ws.closed.iter().enumerate().rev() {
        if ui.button(c.path.display().to_string()).clicked() {
            reopen = Some(i);
        }
    }
    if let Some(i) = reopen {
        a.reopen_closed(Some(i));
    }
}

fn draw_recent_workspaces(a: &mut MyEditApp, ui: &mut Ui) {
    let list: Vec<PathBuf> = a.settings.workspace.recent_workspaces.clone();
    if list.is_empty() {
        return;
    }
    ui.separator();
    let mut open = None;
    for p in &list {
        if ui.button(p.display().to_string()).clicked() {
            open = Some(p.clone());
        }
    }
    if let Some(p) = open {
        a.open_workspace(&p);
    }
}

pub(super) fn draw_templates(a: &mut MyEditApp, ui: &mut Ui) {
    let dir = MyEditApp::templates_dir();
    let mut files: Vec<PathBuf> = dir
        .as_ref()
        .and_then(|d| std::fs::read_dir(d).ok())
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file())
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    if files.is_empty() {
        ui.label(RichText::new("No hay plantillas: añade archivos a la carpeta").weak());
    }
    let mut pick = None;
    for f in &files {
        if let Some(n) = f.file_name() {
            if ui.button(n.to_string_lossy()).clicked() {
                pick = Some(f.clone());
            }
        }
    }
    ui.separator();
    if ui.button("Abrir la carpeta de plantillas").clicked() {
        a.open_templates_folder();
    }
    if let Some(f) = pick {
        match std::fs::read(&f) {
            Ok(b) if b.len() <= 16 << 20 => {
                let text = String::from_utf8_lossy(b.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&b))
                    .into_owned();
                a.new_tab_with(&text);
            }
            Ok(_) => a.set_message("Plantilla demasiado grande (máximo 16 MB)"),
            Err(e) => a
                .errors
                .push_back(format!("No se pudo leer la plantilla:\n{e}")),
        }
    }
}

fn draw_reopen_encoding(a: &mut MyEditApp, ui: &mut Ui) {
    let enabled = a.tabs[a.active].doc.path().is_some();
    let encs = a.encoding_list();
    let mut pick = None;
    ui.add_enabled_ui(enabled, |ui| {
        if ui.button("Detectar automáticamente").clicked() {
            pick = Some(None);
        }
        ui.separator();
        for e in encs {
            if ui.button(e.name()).clicked() {
                pick = Some(Some(e));
            }
        }
    });
    if let Some(e) = pick {
        ui.close();
        a.reopen_with_encoding(e);
    }
}

fn draw_convert_encoding(a: &mut MyEditApp, ui: &mut Ui) {
    let cur = a.tabs[a.active].doc.encoding();
    let mut pick = None;
    for e in a.encoding_list() {
        if ui.radio(e == cur, e.name()).clicked() {
            pick = Some(e);
        }
    }
    ui.separator();
    let mut bom = a.tabs[a.active].doc.has_bom();
    if ui
        .add_enabled(
            !cur.bom().is_empty(),
            eframe::egui::Checkbox::new(&mut bom, "Con BOM"),
        )
        .changed()
    {
        a.toggle_bom();
    }
    if let Some(e) = pick {
        a.convert_encoding(e);
    }
}

fn draw_date_presets(a: &mut MyEditApp, ui: &mut Ui) {
    let t = insert::now_local();
    let mut pick = None;
    ui.menu_button("Fecha y hora con formato", |ui| {
        for (name, fmt) in insert::DATE_PRESETS {
            let sample = insert::format_date(fmt, &t);
            if ui.button(format!("{name}: {sample}")).clicked() {
                pick = Some(sample);
            }
        }
    });
    if let Some(s) = pick {
        ui.close();
        a.insert_text(&s);
    }
}

fn draw_tools(a: &mut MyEditApp, ui: &mut Ui) {
    let tools = a.settings.workspace.tools.clone();
    if tools.is_empty() {
        ui.label(RichText::new("(ninguna: Herramientas › Preferencias…)").weak());
    }
    let mut run = None;
    for (i, t) in tools.iter().enumerate() {
        if ui.button(&t.name).clicked() {
            run = Some(i);
        }
    }
    if let Some(i) = run {
        let t = tools[i].clone();
        a.run_tool(&t);
    }
}
