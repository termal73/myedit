//! Registration of the feature modules' command tables (multiple
//! selections, text transforms, find in files) in the command registry, so
//! that menus, the palette and "Atajos de teclado" cover all of them.
//!
//! Child module of `app`: each table entry becomes a [`Command::with_arg`]
//! whose argument is its index in the table.

use eframe::egui::Context;

use super::app_commands::{edit_with, json_detected, AppRegistry};
use super::MyEditApp;
use crate::commands::{Chord, Command, Menu, Scope};
use crate::editor::multisel::{multisel_commands, MultiselCommand};
use crate::grep_ui::grep_commands;
use crate::json_panel::records_commands;
use crate::transforms_ui::{self, Started};

/// Submenu of Editar with the multi-selection commands.
const MULTISEL_MENU: &str = "Selección múltiple";

fn multisel_chord(c: &MultiselCommand) -> Chord {
    Chord::from_event(c.shortcut.logical_key, c.shortcut.modifiers)
}

/// Multi-selection commands: Editar, groups 40-49, editor scope.
pub(super) fn register_multisel(r: &mut AppRegistry) {
    fn run(a: &mut MyEditApp, ctx: &Context, i: usize) {
        let c = &multisel_commands()[i];
        edit_with(a, |t, out| (c.run)(&mut t.ed, ctx, &mut t.doc, out));
    }
    for (i, c) in multisel_commands().iter().enumerate() {
        let mut cmd = Command::with_arg(c.id, c.name, Menu::Editar, run, i)
            .scope(Scope::Editor)
            .menu(40)
            .submenu(MULTISEL_MENU);
        if c.id == "edit.single_selection" {
            // Esc belongs to `edit.escape` below.
            cmd = cmd.enabled(|a| {
                if a.tabs[a.active].ed.has_multi() {
                    Ok(())
                } else {
                    Err("Solo hay una selección")
                }
            });
        } else {
            cmd = cmd.chords(&[multisel_chord(c)]);
        }
        r.add(cmd);
    }
    // Esc in the editor: collapses several selections to the primary one;
    // with a single selection it closes the find bar.
    r.add(
        Command::new(
            "edit.escape",
            "Esc: dejar solo la selección principal o cerrar la búsqueda",
            Menu::Editar,
            |a: &mut MyEditApp, _| {
                let ed = &mut a.tabs[a.active].ed;
                // A pending accent or a selection mode (0.7.0) go first.
                let accent = ed.accent().is_some();
                ed.set_accent(None);
                if ed.end_sel_mode() || accent {
                    return;
                }
                if ed.has_multi() {
                    ed.collapse_selections();
                } else {
                    a.close_find();
                }
            },
        )
        .keys(&["Escape"])
        .scope(Scope::Editor)
        .enabled(|a| {
            let ed = &a.tabs[a.active].ed;
            if ed.has_multi() || a.find_open || ed.sel_mode().is_some() || ed.accent().is_some() {
                Ok(())
            } else {
                Err("No hay varias selecciones ni barra de búsqueda abierta")
            }
        })
        .hidden(),
    );
    r.add_widget(Menu::Editar, Some(MULTISEL_MENU), 49, |_, ui| {
        ui.label(
            eframe::egui::RichText::new(
                "Alt+arrastrar: selección en columna · Ctrl+clic: añadir cursor",
            )
            .small()
            .weak(),
        );
    });
}

// ----------------------------------------------------------------------
// Text transformations (menu Convertir)
// ----------------------------------------------------------------------

/// Submenu and group of a transformation in the Convertir menu.
fn transform_place(id: &str, category: &str) -> (&'static str, u16) {
    let rest = id.split_once('.').map_or(id, |(_, r)| r);
    match category {
        "Convertir" => {
            if [
                "upper",
                "lower",
                "title",
                "invert_case",
                "snake",
                "camel",
                "pascal",
                "kebab",
                "constant",
            ]
            .contains(&rest)
            {
                ("Mayúsculas y minúsculas", 10)
            } else if ["nfc", "nfd", "nfkc", "nfkd", "fullwidth", "halfwidth"].contains(&rest) {
                ("Unicode y ancho de caracteres", 10)
            } else if ["tabify", "untabify"].contains(&rest) {
                ("Espacios y sangría", 20)
            } else {
                ("Codificar y decodificar", 10)
            }
        }
        "Ordenar" => ("Ordenar y quitar duplicados", 30),
        _ => {
            if rest.contains("comment") {
                ("Comentarios", 20)
            } else if rest.starts_with("trim")
                || rest.contains("empty")
                || rest.contains("blank")
                || rest.contains("dent")
            {
                ("Espacios y sangría", 20)
            } else {
                ("Líneas", 20)
            }
        }
    }
}

/// Why the active document cannot be transformed now, if it cannot.
fn can_transform(a: &MyEditApp) -> Result<(), &'static str> {
    let t = &a.tabs[a.active];
    let replacing = a.replace_job.as_ref().is_some_and(|j| j.tab == t.id);
    if let Some(r) = t.lock_reason(replacing) {
        Err(r)
    } else if a.transform_job.is_some() {
        Err("Ya hay una transformación en curso")
    } else if !matches!(t.doc.load_state(), myedit_core::LoadState::Ready) {
        Err("El documento aún se está cargando")
    } else {
        Ok(())
    }
}

/// Transformations: all in the Convertir menu (by submenu); in the
/// palette under their own category (Convertir, Editar, Ordenar).
pub(super) fn register_transforms(r: &mut AppRegistry) {
    fn run(a: &mut MyEditApp, ctx: &Context, i: usize) {
        a.run_transform(ctx, i);
    }
    for (i, c) in transforms_ui::commands().iter().enumerate() {
        let category = match c.category {
            "Editar" => Menu::Editar,
            _ => Menu::Convertir,
        };
        let (sub, group) = transform_place(c.id, c.category);
        let mut cmd = Command::with_arg(c.id, c.name, category, run, i)
            .scope(Scope::Editor)
            .enabled(can_transform)
            .in_menu(Menu::Convertir, group)
            .submenu(sub);
        if let Some(k) = c.shortcut {
            cmd = cmd.keys(&[k]);
        }
        // Two-stroke shortcuts (0.8.0), as in Visual Studio.
        match c.id {
            "edit.comment" => cmd = cmd.seqs(&["Ctrl+K, Ctrl+C"]),
            "edit.uncomment" => cmd = cmd.seqs(&["Ctrl+K, Ctrl+U"]),
            _ => {}
        }
        r.add(cmd);
    }
}

impl MyEditApp {
    /// Runs transformation `i` (index in `transforms_ui::commands()`) on
    /// the selections of the active tab: right away, or as a background
    /// job for big work.
    pub(super) fn run_transform(&mut self, ctx: &Context, i: usize) {
        if let Err(r) = can_transform(self) {
            self.set_message(r);
            return;
        }
        let tab = &mut self.tabs[self.active];
        match transforms_ui::start_with(ctx, &mut tab.ed, &mut tab.doc, tab.id, i, &self.ss.sort) {
            Ok(Started::Done(msg, edited)) => {
                if edited {
                    tab.clear_matches();
                }
                self.set_message(msg);
                self.editor_output(crate::editor::EditorOutput {
                    edited,
                    ..Default::default()
                });
            }
            Ok(Started::Job(job)) => {
                self.set_message(format!("{}: en segundo plano…", job.name()));
                self.transform_job = Some(*job);
            }
            Err(e) => self.set_message(e.to_string()),
        }
    }

    /// Installs a finished background transformation.
    pub(super) fn poll_transform_job(&mut self) {
        let Some(job) = &self.transform_job else {
            return;
        };
        let Some(idx) = self.tab_index(job.tab) else {
            job.cancel();
            self.transform_job = None;
            return;
        };
        let tab = &mut self.tabs[idx];
        let Some((msg, edited)) = job.poll(&mut tab.ed, &mut tab.doc) else {
            return;
        };
        self.transform_job = None;
        if edited {
            // Like any other edit: the results stay, marked stale.
            tab.matches.clear();
            tab.mark_results_stale();
        }
        self.set_message(msg);
    }
}

// ----------------------------------------------------------------------
// Find / replace in files (menu Buscar, group 25)
// ----------------------------------------------------------------------

/// "Buscar en archivos" commands: Buscar group 25 (the results toggle goes
/// to Ver next to "Resultados de búsqueda").
pub(super) fn register_grep(r: &mut AppRegistry) {
    fn run(a: &mut MyEditApp, _: &Context, i: usize) {
        let c = &grep_commands()[i];
        let gc = a.grep_context();
        (c.run)(&mut a.grep, &gc);
    }
    for (i, c) in grep_commands().iter().enumerate() {
        let mut cmd = Command::with_arg(c.id, c.name, Menu::Buscar, run, i);
        if let Some(s) = &c.shortcut {
            cmd = cmd.chords(&[Chord::from_event(s.logical_key, s.modifiers)]);
        }
        cmd = match c.id {
            "grep.cancel" => cmd.enabled(|a| {
                if a.grep.is_busy() {
                    Ok(())
                } else {
                    Err("No hay ninguna búsqueda en archivos en curso")
                }
            }),
            "grep.toggle_results" => cmd.in_menu(Menu::Ver, 20).checked(|a| a.grep.panel_open),
            _ => cmd.menu(25),
        };
        r.add(cmd);
    }
}

// ----------------------------------------------------------------------
// "Datos" panel (JSON, CSV/TSV, SQL dumps)
// ----------------------------------------------------------------------

/// The panel's commands: the toggle in Ver (where the JSON panel entry
/// was), the rest in Herramientas › Datos. The toggle is Ctrl+Alt+D
/// (Ctrl+Shift+D, first suggested, is "Duplicar línea").
pub(super) fn register_records(r: &mut AppRegistry) {
    fn run(a: &mut MyEditApp, _: &Context, i: usize) {
        let c = &records_commands()[i];
        (c.run)(&mut a.json);
        if c.id != "datos.panel" {
            // Panel actions apply when the panel is shown.
            a.json.open = true;
        }
    }
    for (i, c) in records_commands().iter().enumerate() {
        let mut cmd = Command::with_arg(c.id, c.name, Menu::Ver, run, i).enabled(json_detected);
        if let Some(k) = c.shortcut {
            cmd = cmd.keys(&[k]);
        }
        cmd = if c.id == "datos.panel" {
            cmd.checked(|a| a.json.open && json_detected(a).is_ok())
                .menu(10)
        } else {
            cmd.in_menu(Menu::Herramientas, 20).submenu("Datos")
        };
        r.add(cmd);
    }
}

// ----------------------------------------------------------------------
// Plug-ins compatibles con EmEditor (Herramientas › Plug-ins)
// ----------------------------------------------------------------------

/// One palette / keybinding command per plug-in (`plugin.<name>`), the
/// plug-in entries (with their icons and state) in Herramientas ›
/// Plug-ins, and "Administrar plug-ins…".
#[cfg(all(windows, feature = "emeditor-plugins"))]
pub(super) fn register_plugins(r: &mut AppRegistry) {
    use super::plugins_ui::{draw_plugins_menu, plugin_slots, run_slot, PLUGINS_MENU};
    fn run(a: &mut MyEditApp, _: &Context, i: usize) {
        run_slot(a, i);
    }
    for (i, s) in plugin_slots().iter().enumerate() {
        r.add(Command::with_arg(s.id, s.name, Menu::Herramientas, run, i));
    }
    r.add_widget(
        Menu::Herramientas,
        Some(PLUGINS_MENU),
        70,
        draw_plugins_menu,
    );
    r.add(
        Command::new(
            "plugins.manage",
            "Administrar plug-ins…",
            Menu::Herramientas,
            |a: &mut MyEditApp, _: &Context| a.plugins_open_manager(),
        )
        .menu(71)
        .submenu(PLUGINS_MENU),
    );
}
