//! The editor's commands (registry in `commands.rs`) and everything that
//! dispatches them: keyboard shortcuts, the menu bar, the command palette
//! and the "Atajos de teclado" dialog.
//!
//! Child module of `app` so command functions can use the app's internals.
//!
//! # Extension points
//!
//! Each area registers its commands from a `register_*` function called by
//! [`build_registry`]. A feature module adds one function with signature
//! `fn register(r: &mut AppRegistry)` and a call in `build_registry`; menu
//! groups are spaced by 10 so new items can go between existing ones:
//!
//! * feat/multisel: `Menu::Editar`, groups 40-49 (selection commands).
//! * feat/transforms: `Menu::Convertir` (line ops, case, trim, tabify,
//!   comment, encode/decode, sort/dedupe), any group.
//! * feat/grep: `Menu::Buscar` group 25 ("Buscar en archivos…") and/or
//!   `Menu::Herramientas`.

use std::rc::Rc;

use eframe::egui::{
    self, Align, Button, Context, Event, Key, Layout, Modifiers, RichText, TextEdit, Ui,
    ViewportCommand,
};

use super::menu_layout::menu_scroll;
use super::{Dialog, MyEditApp, RELOAD_WHILE_SAVING, WRAP_LIMIT};
use crate::commands::{
    is_modifier_key, seq_label, Chord, Command, Menu, MenuNode, Registry, Scope, Seq,
};
use crate::editor::EditorOutput;
use crate::fuzzy::{self, Haystack};
use crate::i18n::tr;
use crate::keybindings::{self, reserved_owner, CommandKeys, Keymap, Overrides};
use crate::palette::{Palette, PaletteItem, PaletteOutcome};
use crate::settings::{LargeFileReads, Theme, DEFAULT_FONT_SIZE};

pub(super) type AppCommand = Command<MyEditApp>;
pub(super) type AppRegistry = Registry<MyEditApp>;

/// A command of the app (fixes the closure types for `Command::new`).
fn cmd(
    id: &'static str,
    name: &'static str,
    category: Menu,
    run: fn(&mut MyEditApp, &Context),
) -> AppCommand {
    Command::new(id, name, category, run)
}

/// Every command of the app, in palette / dialog order.
pub(super) fn build_registry() -> AppRegistry {
    let mut r = build_registry_unarranged();
    // The submenus of the menu bar (menu_layout.rs).
    super::menu_layout::apply(&mut r);
    r
}

/// Every command, where its module put it in the menus.
pub(super) fn build_registry_unarranged() -> AppRegistry {
    let mut r = AppRegistry::new();
    register_file(&mut r);
    register_edit(&mut r);
    register_search(&mut r);
    register_view(&mut r);
    // Menu "Convertir": filled by feat/transforms.
    register_tools(&mut r);
    register_window(&mut r);
    register_help(&mut r);
    // Feature modules (feature_commands.rs adapts their command tables).
    super::feature_commands::register_multisel(&mut r);
    super::feature_commands::register_transforms(&mut r);
    super::feature_commands::register_grep(&mut r);
    super::feature_commands::register_records(&mut r);
    // Filter, bookmarks, word markers, folding (lines_ui.rs).
    super::lines_ui::register(&mut r);
    super::searchsort_ui::register(&mut r);
    super::display_commands::register(&mut r);
    super::views::register_views(&mut r);
    super::compare::register_compare(&mut r);
    super::ws_commands::register(&mut r);
    super::nav_commands::register(&mut r);
    super::panels_commands::register(&mut r);
    // CSV / TSV mode and column tools (csv_ui.rs).
    super::csv_ui::register(&mut r);
    super::winhelp_ui::register(&mut r);
    #[cfg(all(windows, feature = "emeditor-plugins"))]
    super::feature_commands::register_plugins(&mut r);
    super::macros_ui::register(&mut r);
    super::filetools::register(&mut r);
    super::code_commands::register_code(&mut r);
    // Git, explorer / projects, AI assistant (side_commands.rs).
    super::side_commands::register(&mut r);
    super::trust_ui::register(&mut r);
    // Toolbars, context and user menus, language (custom_ui.rs).
    super::custom_ui::register(&mut r);
    // File types, settings synchronisation (config_ui.rs).
    super::config_ui::register(&mut r);
    r
}

/// Commands registered only on some platforms, documented on every one
/// (docs/keymap.md is the same file everywhere, marked "solo Windows"):
/// `(id, name, menu path)`. The EmEditor plug-in host exists on Windows
/// with the `emeditor-plugins` feature only; there a test checks that
/// these rows match the registry.
#[cfg(test)]
const WINDOWS_ONLY_COMMANDS: &[(&str, &str, &str)] = &[
    (
        "plugins.manage",
        "Administrar plug-ins…",
        "Herramientas › Plug-ins",
    ),
    (
        "window.tray",
        "Icono en la bandeja del sistema",
        "Ventana › Ventana e inicio",
    ),
];

// ----------------------------------------------------------------------
// Predicates
// ----------------------------------------------------------------------

fn can_undo(app: &MyEditApp) -> Result<(), &'static str> {
    if app.tabs[app.active].doc.can_undo() {
        Ok(())
    } else {
        Err("No hay nada que deshacer")
    }
}

fn can_redo(app: &MyEditApp) -> Result<(), &'static str> {
    if app.tabs[app.active].doc.can_redo() {
        Ok(())
    } else {
        Err("No hay nada que rehacer")
    }
}

fn can_reload(app: &MyEditApp) -> Result<(), &'static str> {
    let doc = &app.tabs[app.active].doc;
    if doc.is_saving() {
        Err(RELOAD_WHILE_SAVING)
    } else if doc.path().is_none() {
        Err("El documento no tiene archivo")
    } else {
        Ok(())
    }
}

fn wrap_allowed(app: &MyEditApp) -> Result<(), &'static str> {
    if app.tabs[app.active].doc.byte_len() > WRAP_LIMIT {
        Err("El ajuste de línea se desactiva en archivos de más de 50 MB para que el desplazamiento siga siendo instantáneo.")
    } else {
        Ok(())
    }
}

pub(super) fn json_detected(app: &MyEditApp) -> Result<(), &'static str> {
    if app.json.detected(app.tabs[app.active].id).is_some() {
        Ok(())
    } else {
        Err("El documento activo no es JSON, JSON Lines, CSV/TSV ni un volcado SQL")
    }
}

// ----------------------------------------------------------------------
// Registration
// ----------------------------------------------------------------------

fn register_file(r: &mut AppRegistry) {
    let m = Menu::Archivo;
    r.add(
        cmd("file.new", "Nuevo", m, |a, _| a.new_tab())
            .keys(&["Ctrl+N"])
            .menu(10),
    );
    r.add(
        cmd("file.open", "Abrir…", m, |a, _| a.open_dialog())
            .keys(&["Ctrl+O"])
            .menu(10),
    );
    r.add_widget(
        m,
        Some("Abrir recientes"),
        10,
        super::ws_commands::draw_recent_files,
    );
    r.add(cmd(
        "file.clear_recent",
        "Borrar la lista de archivos recientes",
        m,
        |a, _| {
            a.settings.recent.clear();
            a.settings.save();
        },
    ));
    r.add(
        cmd("file.save", "Guardar", m, |a, _| {
            a.save_tab(a.active, false)
        })
        .keys(&["Ctrl+S"])
        .menu(20),
    );
    r.add(
        cmd("file.save_as", "Guardar como…", m, |a, _| {
            a.show_save_as(a.active, false)
        })
        .keys(&["Ctrl+Shift+S"])
        .menu(20),
    );
    r.add(
        cmd("file.reload", "Recargar desde el disco", m, |a, _| {
            a.reload_active();
        })
        .enabled(can_reload)
        .menu(20),
    );
    r.add(
        cmd("file.close_tab", "Cerrar pestaña", m, |a, _| {
            a.request_close(a.active)
        })
        .keys(&["Ctrl+W"])
        .menu(30),
    );
    r.add(
        cmd("file.exit", "Salir", m, |_, ctx| {
            ctx.send_viewport_cmd(ViewportCommand::Close)
        })
        .hint("Alt+F4")
        .menu(30),
    );
}

pub(super) fn edit_with(a: &mut MyEditApp, f: impl FnOnce(&mut super::Tab, &mut EditorOutput)) {
    let mut out = EditorOutput::default();
    let tab = &mut a.tabs[a.active];
    f(tab, &mut out);
    a.editor_output(out);
}

fn register_edit(r: &mut AppRegistry) {
    let m = Menu::Editar;
    r.add(
        cmd("edit.undo", "Deshacer", m, |a, _| {
            edit_with(a, |t, out| t.ed.undo(&mut t.doc, out))
        })
        .keys(&["Ctrl+Z"])
        .scope(Scope::Editor)
        .enabled(can_undo)
        .menu(10),
    );
    r.add(
        cmd("edit.redo", "Rehacer", m, |a, _| {
            edit_with(a, |t, out| t.ed.redo(&mut t.doc, out))
        })
        .keys(&["Ctrl+Y", "Ctrl+Shift+Z"])
        .scope(Scope::Editor)
        .enabled(can_redo)
        .menu(10),
    );
    r.add(
        cmd("edit.cut", "Cortar", m, |a, ctx| {
            edit_with(a, |t, out| t.ed.copy_or_warn(ctx, &mut t.doc, true, out))
        })
        .keys(&["Ctrl+X"])
        .scope(Scope::Editor)
        .tooltip("Sin selección, corta la línea del cursor")
        .menu(20),
    );
    r.add(
        cmd("edit.copy", "Copiar", m, |a, ctx| {
            edit_with(a, |t, out| t.ed.copy_or_warn(ctx, &mut t.doc, false, out))
        })
        .keys(&["Ctrl+C"])
        .scope(Scope::Editor)
        .tooltip("Sin selección, copia la línea del cursor")
        .menu(20),
    );
    r.add(
        cmd("edit.paste", "Pegar", m, |a, ctx| {
            // The clipboard text arrives as a paste event next frame and
            // goes to the focused widget: the editor.
            a.focus_editor = true;
            ctx.send_viewport_cmd(ViewportCommand::RequestPaste);
        })
        .keys(&["Ctrl+V"])
        .scope(Scope::Editor)
        .menu(20),
    );
    r.add(
        cmd("edit.select_all", "Seleccionar todo", m, |a, _| {
            let t = &mut a.tabs[a.active];
            let len = t.doc.byte_len();
            // Narrowed: only the narrowed lines.
            let r = t.ed.narrowed_bytes(&t.doc).unwrap_or(0..len);
            t.ed.select(&mut t.doc, r);
        })
        .keys(&["Ctrl+A"])
        .scope(Scope::Editor)
        .menu(30),
    );
    r.add(
        cmd(
            "edit.toggle_overwrite",
            "Modo sobrescribir (Insert)",
            m,
            |a, _| {
                let ed = &mut a.tabs[a.active].ed;
                ed.overwrite = !ed.overwrite;
            },
        )
        .keys(&["Insert"])
        .scope(Scope::Editor)
        .checked(|a| a.tabs[a.active].ed.overwrite)
        .menu(30),
    );
}

fn register_search(r: &mut AppRegistry) {
    let m = Menu::Buscar;
    r.add(
        cmd("search.find", "Buscar…", m, |a, _| a.open_find(false))
            .keys(&["Ctrl+F"])
            .menu(10),
    );
    r.add(
        cmd("search.replace", "Reemplazar…", m, |a, _| {
            a.open_find(true)
        })
        .keys(&["Ctrl+H"])
        .menu(10),
    );
    r.add(
        cmd("search.find_next", "Buscar siguiente", m, |a, ctx| {
            a.find(ctx, false)
        })
        .keys(&["F3"])
        .menu(10),
    );
    r.add(
        cmd("search.find_prev", "Buscar anterior", m, |a, ctx| {
            a.find(ctx, true)
        })
        .keys(&["Shift+F3"])
        .menu(10),
    );
    r.add(
        cmd("search.find_all", "Buscar todas…", m, |a, _| {
            a.open_find(false);
            if !a.search.query.is_empty() {
                a.find_all();
            }
        })
        // Ctrl+Shift+F is "Buscar en archivos" (grep.find).
        .keys(&["Ctrl+Alt+F"])
        .menu(20),
    );
    r.add(
        cmd("search.next_result", "Resultado siguiente", m, |a, _| {
            a.step_result(true)
        })
        .keys(&["F8"])
        .menu(20),
    );
    r.add(
        cmd("search.prev_result", "Resultado anterior", m, |a, _| {
            a.step_result(false)
        })
        .keys(&["Shift+F8"])
        .menu(20),
    );
    r.add(
        cmd("search.goto_line", "Ir a…", m, |a, _| {
            a.dialog = Some(Dialog::GoTo {
                input: String::new(),
                error: None,
                focus: true,
            });
        })
        .keys(&["Ctrl+G"])
        .menu(30),
    );
    // Esc in the editor is `edit.escape` (feature_commands.rs): it first
    // collapses multiple selections, then closes the find bar.
    r.add(
        cmd(
            "search.close_find_bar",
            "Cerrar la barra de búsqueda",
            m,
            |a, _| a.close_find(),
        )
        .enabled(|a| {
            if a.find_open {
                Ok(())
            } else {
                Err("La barra de búsqueda no está abierta")
            }
        }),
    );
}

fn register_view(r: &mut AppRegistry) {
    let m = Menu::Ver;
    r.add(
        cmd("view.word_wrap", "Ajuste de línea", m, |a, ctx| {
            a.settings.word_wrap = !a.settings.word_wrap;
            a.mark_settings(ctx.input(|i| i.time));
        })
        .enabled(wrap_allowed)
        .checked(|a| a.settings.word_wrap && wrap_allowed(a).is_ok())
        .menu(10),
    );
    r.add(
        cmd(
            "view.show_whitespace",
            "Mostrar espacios en blanco",
            m,
            |a, ctx| {
                a.settings.show_whitespace = !a.settings.show_whitespace;
                a.mark_settings(ctx.input(|i| i.time));
            },
        )
        .checked(|a| a.settings.show_whitespace)
        .menu(10),
    );
    // The data panel toggle (JSON, CSV, SQL) is `datos.panel`, registered
    // with the other panel commands (feature_commands.rs).
    r.add(
        cmd(
            "view.results_panel",
            "Resultados de búsqueda",
            m,
            |a, _| a.results_open = !a.results_open,
        )
        .checked(|a| a.results_open)
        .menu(20),
    );
    r.add(
        cmd("view.zoom_in", "Acercar", m, |a, ctx| {
            a.zoom(1.1, ctx.input(|i| i.time))
        })
        .keys(&["Ctrl+Plus", "Ctrl+="])
        .menu(30),
    );
    r.add(
        cmd("view.zoom_out", "Alejar", m, |a, ctx| {
            a.zoom(1.0 / 1.1, ctx.input(|i| i.time))
        })
        .keys(&["Ctrl+Minus"])
        .menu(30),
    );
    r.add(
        cmd("view.zoom_reset", "Restablecer zoom", m, |a, ctx| {
            a.settings.font_size = DEFAULT_FONT_SIZE;
            a.mark_settings(ctx.input(|i| i.time));
        })
        .keys(&["Ctrl+0"])
        .menu(30),
    );

    fn set_theme(a: &mut MyEditApp, ctx: &Context, t: Theme) {
        a.settings.theme = t;
        a.mark_settings(ctx.input(|i| i.time));
    }
    r.add(
        cmd("view.theme.system", "Tema: según el sistema", m, |a, c| {
            set_theme(a, c, Theme::System)
        })
        .radio(|a| a.settings.theme == Theme::System)
        .menu(40)
        .submenu("Tema"),
    );
    r.add(
        cmd("view.theme.light", "Tema: claro", m, |a, c| {
            set_theme(a, c, Theme::Light)
        })
        .radio(|a| a.settings.theme == Theme::Light)
        .menu(40)
        .submenu("Tema"),
    );
    r.add(
        cmd("view.theme.dark", "Tema: oscuro", m, |a, c| {
            set_theme(a, c, Theme::Dark)
        })
        .radio(|a| a.settings.theme == Theme::Dark)
        .menu(40)
        .submenu("Tema"),
    );

    fn set_reads(a: &mut MyEditApp, ctx: &Context, mode: LargeFileReads) {
        a.settings.large_file_reads = mode;
        a.mark_settings(ctx.input(|i| i.time));
    }
    const READS: &str = "Lectura de archivos grandes";
    r.add(
        cmd("view.large_reads.auto", "Lectura de archivos grandes: automático", m, |a, c| {
            set_reads(a, c, LargeFileReads::Auto)
        })
        .radio(|a| a.settings.large_file_reads == LargeFileReads::Auto)
        .tooltip("Sin caché solo si el archivo no cabe holgadamente en la RAM (40 % de la memoria total o 60 % de la disponible).")
        .menu(40)
        .submenu(READS),
    );
    r.add(
        cmd("view.large_reads.cached", "Lectura de archivos grandes: usar caché", m, |a, c| {
            set_reads(a, c, LargeFileReads::Cached)
        })
        .radio(|a| a.settings.large_file_reads == LargeFileReads::Cached)
        .tooltip("Lee siempre a través de la caché de Windows: las búsquedas repetidas van desde la RAM, pero un archivo mayor que la RAM la llena.")
        .menu(40)
        .submenu(READS),
    );
    r.add(
        cmd("view.large_reads.uncached", "Lectura de archivos grandes: sin caché", m, |a, c| {
            set_reads(a, c, LargeFileReads::Uncached)
        })
        .radio(|a| a.settings.large_file_reads == LargeFileReads::Uncached)
        .tooltip("Indexa y busca leyendo el disco directamente: la memoria no crece aunque el archivo sea enorme.")
        .menu(40)
        .submenu(READS),
    );
    r.add_widget(m, Some(READS), 41, |_, ui| {
        ui.label(
            RichText::new("Se aplica a los archivos que se abran a partir de ahora.")
                .small()
                .weak(),
        );
    });
}

fn register_tools(r: &mut AppRegistry) {
    let m = Menu::Herramientas;
    r.add(
        cmd(
            "tools.command_palette",
            "Paleta de comandos…",
            m,
            |a, _| a.open_palette(),
        )
        .keys(&["Ctrl+Shift+P"])
        .menu(10),
    );
    r.add(
        cmd("tools.keybindings", "Atajos de teclado…", m, |a, _| {
            a.dialog = Some(Dialog::Keybindings(KbDialog::default()));
        })
        .menu(10),
    );
}

fn register_window(r: &mut AppRegistry) {
    let m = Menu::Ventana;
    r.add(
        cmd("window.next_tab", "Pestaña siguiente", m, |a, _| {
            a.active = (a.active + 1) % a.tabs.len();
            a.on_tab_switch();
        })
        .keys(&["Ctrl+Tab"])
        .menu(10),
    );
    r.add(
        cmd("window.prev_tab", "Pestaña anterior", m, |a, _| {
            a.active = (a.active + a.tabs.len() - 1) % a.tabs.len();
            a.on_tab_switch();
        })
        .keys(&["Ctrl+Shift+Tab"])
        .menu(10),
    );
    r.add_widget(m, None, 20, draw_tab_list);
}

fn register_help(r: &mut AppRegistry) {
    let m = Menu::Ayuda;
    r.add(
        cmd(
            "help.check_updates",
            "Buscar actualizaciones…",
            m,
            |a, ctx| a.updates.check(ctx, true),
        )
        .enabled(|a| {
            if a.updates.busy() {
                Err("Ya se está buscando o descargando")
            } else {
                Ok(())
            }
        })
        .menu(10),
    );
    r.add(
        cmd(
            "help.check_updates_on_start",
            "Buscar actualizaciones al iniciar",
            m,
            |a, ctx| {
                a.settings.check_updates = !a.settings.check_updates;
                if a.settings.check_updates {
                    a.updates.check_soon();
                }
                a.mark_settings(ctx.input(|i| i.time));
            },
        )
        .checked(|a| a.settings.check_updates)
        .menu(10),
    );
    r.add(
        cmd("help.about", "Acerca de My Edit", m, |a, _| {
            a.dialog = Some(Dialog::About)
        })
        .menu(20),
    );
}

// ----------------------------------------------------------------------
// Menu widgets
// ----------------------------------------------------------------------

fn draw_tab_list(a: &mut MyEditApp, ui: &mut Ui) {
    let mut switch = None;
    for (i, t) in a.tabs.iter().enumerate() {
        let dirty = if t.has_unsaved() { "• " } else { "" };
        if ui
            .radio(i == a.active, format!("{dirty}{}", t.title()))
            .clicked()
        {
            switch = Some(i);
        }
    }
    if let Some(i) = switch {
        a.active = i;
        a.on_tab_switch();
    }
}

// ----------------------------------------------------------------------
// State and dispatch
// ----------------------------------------------------------------------

/// Where a command was started from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Source {
    Key,
    Menu,
    Palette,
    #[cfg_attr(not(feature = "e2e"), allow(dead_code))]
    Script,
}

pub(super) struct CommandState {
    pub reg: Rc<AppRegistry>,
    pub overrides: Overrides,
    pub keymap: Keymap,
    pub palette: Option<Palette>,
    /// Id of the last command run (status / e2e checks).
    pub last_run: Option<&'static str>,
    /// First chord of a two-stroke shortcut, waiting for the second.
    pub pending: Option<Chord>,
}

fn resolve(reg: &AppRegistry, ov: &Overrides) -> Keymap {
    let keys: Vec<CommandKeys> = reg
        .commands()
        .iter()
        .map(|c| CommandKeys {
            id: c.id,
            name: c.name,
            defaults: &c.keys,
            seqs: &c.seqs,
        })
        .collect();
    Keymap::resolve(&keys, ov)
}

impl CommandState {
    pub fn new() -> CommandState {
        let reg = Rc::new(build_registry());
        let overrides = Overrides::load();
        let keymap = resolve(&reg, &overrides);
        CommandState {
            reg,
            overrides,
            keymap,
            palette: None,
            last_run: None,
            pending: None,
        }
    }

    fn rebuild_keymap(&mut self) {
        self.keymap = resolve(&self.reg, &self.overrides);
    }

    /// Builds the registry again (the macro list changed: its dynamic
    /// commands) and re-applies the user's shortcuts.
    pub fn rebuild(&mut self) {
        self.reg = Rc::new(build_registry());
        self.rebuild_keymap();
    }

    /// Text shown next to a command: its first shortcut, or its hint.
    pub fn shortcut_label(&self, i: usize) -> String {
        match (self.keymap.chords[i].first(), self.keymap.seqs[i].first()) {
            (Some(c), _) => c.label(),
            (None, Some(q)) => seq_label(q),
            (None, None) => self.reg.commands()[i].hint.unwrap_or("").to_string(),
        }
    }

    pub fn all_labels(&self, i: usize) -> String {
        let mut v: Vec<String> = self.keymap.chords[i].iter().map(Chord::label).collect();
        v.extend(self.keymap.seqs[i].iter().map(seq_label));
        if let Some(h) = self.reg.commands()[i].hint {
            v.push(format!("{h} (sistema)"));
        }
        v.join(", ")
    }
}

impl MyEditApp {
    /// Non-blocking notice of keybinding problems found at startup.
    pub(super) fn report_keybinding_warnings(&mut self) {
        let n = self.cmds.keymap.warnings.len();
        if n > 0 {
            self.set_message(format!(
                "Atajos de teclado: {n} aviso{} en {} (Herramientas › Atajos de teclado…)",
                if n == 1 { "" } else { "s" },
                keybindings::FILE_NAME
            ));
        }
    }

    /// Runs a command by id (scripts, e2e, other modules).
    #[cfg_attr(not(feature = "e2e"), allow(dead_code))] // API for scripts / feature modules
    pub(super) fn run_command(&mut self, ctx: &Context, id: &str) -> Result<(), String> {
        let i = self
            .cmds
            .reg
            .index_of(id)
            .ok_or_else(|| format!("comando desconocido «{id}»"))?;
        self.run_index(ctx, i, Source::Script)
    }

    pub(super) fn run_index(&mut self, ctx: &Context, i: usize, src: Source) -> Result<(), String> {
        let reg = self.cmds.reg.clone();
        let c = &reg.commands()[i];
        if let Err(reason) = c.is_enabled(self) {
            let msg = if reason.is_empty() {
                format!("«{}» no está disponible ahora", c.name)
            } else {
                format!("«{}»: {reason}", c.name)
            };
            if src != Source::Key {
                self.set_message(msg.clone());
            }
            return Err(msg);
        }
        if src == Source::Palette {
            self.settings.add_recent_command(c.id);
            self.mark_settings(ctx.input(|i| i.time));
        }
        if c.scope == Scope::Editor && src != Source::Key {
            self.focus_editor = true;
        }
        self.cmds.last_run = Some(c.id);
        self.macro_record_command(c.id);
        c.call(self, ctx);
        Ok(())
    }

    /// Runs the commands whose shortcuts were pressed this frame, removing
    /// those key events so the editor and text boxes do not see them.
    /// Disabled commands and editor-only commands without editor focus let
    /// the key through.
    pub(super) fn dispatch_shortcuts(&mut self, ctx: &Context, editor_focused: bool) {
        if self.dialog.is_some()
            || !self.errors.is_empty()
            || self.cmds.palette.is_some()
            || self.macros.modal_open()
            || self.wh_modal_open()
            || self.cui_modal_open()
            || self.config_modal_open()
        {
            self.cmds.pending = None;
            return;
        }
        let events = ctx.input(|i| i.events.clone());
        let mut hits: Vec<(usize, usize)> = Vec::new();
        // Key events eaten by a two-stroke shortcut (prefix or second key).
        let mut eaten: Vec<usize> = Vec::new();
        for (n, ev) in events.iter().enumerate() {
            let Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } = ev
            else {
                continue;
            };
            if is_modifier_key(*key) {
                continue;
            }
            let ch = Chord::from_event(*key, *modifiers);
            if let Some(first) = self.cmds.pending.take() {
                eaten.push(n);
                if ch.key == Key::Escape && !ch.ctrl && !ch.alt && !ch.shift {
                    self.set_message("Atajo de dos pulsaciones cancelado");
                    continue;
                }
                let q: Seq = [first, ch];
                match self.cmds.keymap.lookup_seq(q) {
                    Some(i) => {
                        let c = &self.cmds.reg.commands()[i];
                        if c.scope == Scope::Editor && !editor_focused {
                            self.set_message(format!(
                                "«{}» solo funciona con el cursor en el editor",
                                c.name
                            ));
                        } else if !c.is_visible(self) {
                            self.set_message(format!("{} no es un atajo", seq_label(&q)));
                        } else {
                            // Disabled commands say why (run_index).
                            let _ = self.run_index(ctx, i, Source::Menu);
                        }
                    }
                    None => self.set_message(format!("{} no es un atajo", seq_label(&q))),
                }
                continue;
            }
            if self.cmds.keymap.lookup(ch).is_none() && self.cmds.keymap.is_prefix(ch) {
                eaten.push(n);
                self.cmds.pending = Some(ch);
                self.set_message(format!(
                    "{} pulsado: esperando la segunda tecla… (Esc cancela)",
                    ch.label()
                ));
                continue;
            }
            let Some(i) = self.cmds.keymap.lookup(ch) else {
                continue;
            };
            let c = &self.cmds.reg.commands()[i];
            if (c.scope == Scope::Editor && !editor_focused)
                || !c.is_visible(self)
                || c.is_enabled(self).is_err()
            {
                continue;
            }
            hits.push((n, i));
        }
        if hits.is_empty() && eaten.is_empty() {
            return;
        }
        ctx.input_mut(|inp| {
            let mut n = 0;
            inp.events.retain(|_| {
                let keep = !hits.iter().any(|h| h.0 == n) && !eaten.contains(&n);
                n += 1;
                keep
            });
        });
        for (_, i) in hits {
            let _ = self.run_index(ctx, i, Source::Key);
        }
    }

    // ------------------------------------------------------------------
    // Menu bar
    // ------------------------------------------------------------------

    pub(super) fn menu_bar(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let reg = self.cmds.reg.clone();
        let mut run = None;
        let mut end = ui.min_rect().left();
        egui::MenuBar::new().ui(ui, |ui| {
            for m in Menu::ALL {
                let r = ui.menu_button(tr(m.title()), |ui| {
                    menu_scroll(ui, |ui| {
                        let tree = reg.menu_tree(m);
                        if tree.is_empty() {
                            ui.label(RichText::new(tr("(sin comandos todavía)")).weak());
                        }
                        self.menu_nodes(ui, &reg, &tree, &mut run);
                    });
                });
                end = end.max(r.response.rect.right());
            }
            // The user's own menus (custom_ui.rs).
            end = end.max(self.cui_user_menus(ui, &reg, &mut run));
        });
        // Where the menus end (the title bar's free area starts there).
        self.wh.menu_end = end;
        if let Some(i) = run {
            let _ = self.run_index(&ctx, i, Source::Menu);
        }
    }

    pub(super) fn menu_nodes(
        &mut self,
        ui: &mut Ui,
        reg: &AppRegistry,
        nodes: &[MenuNode],
        run: &mut Option<usize>,
    ) {
        // Hidden commands are skipped, with the separators and submenus
        // they leave empty.
        let shown: Vec<&MenuNode> = nodes.iter().filter(|n| self.node_visible(reg, n)).collect();
        let mut pending_sep = false;
        let mut any = false;
        for n in shown {
            if matches!(n, MenuNode::Separator) {
                pending_sep = any;
                continue;
            }
            if std::mem::take(&mut pending_sep) {
                ui.separator();
            }
            any = true;
            match n {
                MenuNode::Separator => {}
                MenuNode::Submenu(name, items) => {
                    ui.menu_button(tr(name), |ui| {
                        menu_scroll(ui, |ui| self.menu_nodes(ui, reg, items, run))
                    });
                }
                MenuNode::Widget(w) => (reg.widget(*w))(self, ui),
                MenuNode::Command(i) => {
                    if self.command_item(ui, reg, *i) {
                        *run = Some(*i);
                    }
                }
            }
        }
    }

    /// Command `i` as a menu entry (checkbox, radio button or button with
    /// its shortcut), in the interface language; true when clicked.
    pub(super) fn command_item(&mut self, ui: &mut Ui, reg: &AppRegistry, i: usize) -> bool {
        let c = &reg.commands()[i];
        let state = c.is_enabled(self);
        // Checkable entries drop the "Category: " prefix used for the
        // palette ("Tema: claro" -> "claro").
        let name = tr(c.name);
        let label = name
            .split_once(": ")
            .filter(|_| c.radio)
            .map_or(name, |(_, rest)| rest);
        let resp = match c.checked {
            Some(f) if c.radio => {
                ui.add_enabled(state.is_ok(), egui::RadioButton::new(f(self), label))
            }
            Some(f) => {
                let mut on = f(self);
                ui.add_enabled(state.is_ok(), egui::Checkbox::new(&mut on, label))
            }
            None => ui.add_enabled(
                state.is_ok(),
                Button::new(label).shortcut_text(self.cmds.shortcut_label(i)),
            ),
        };
        let resp = match c.tooltip {
            Some(t) => resp.on_hover_text(tr(t)),
            None => resp,
        };
        let resp = match state {
            Err(r) if !r.is_empty() => resp.on_disabled_hover_text(tr(r)),
            _ => resp,
        };
        resp.clicked()
    }

    fn node_visible(&self, reg: &AppRegistry, n: &MenuNode) -> bool {
        match n {
            MenuNode::Command(i) => {
                let c = &reg.commands()[*i];
                c.is_visible(self) && !self.settings.ui.hidden_menu_items.iter().any(|h| h == c.id)
            }
            MenuNode::Submenu(_, items) => items
                .iter()
                .any(|x| !matches!(x, MenuNode::Separator) && self.node_visible(reg, x)),
            _ => true,
        }
    }

    // ------------------------------------------------------------------
    // Command palette
    // ------------------------------------------------------------------

    pub(super) fn open_palette(&mut self) {
        self.cmds.palette = Some(Palette::new());
    }

    pub(super) fn palette_ui(&mut self, ctx: &Context) {
        let Some(mut p) = self.cmds.palette.take() else {
            return;
        };
        let reg = self.cmds.reg.clone();
        let items: Vec<PaletteItem> = reg
            .commands()
            .iter()
            .enumerate()
            .filter(|(_, c)| c.in_palette && c.is_visible(self))
            .map(|(i, c)| PaletteItem {
                index: i,
                id: c.id,
                name: tr(c.name),
                category: tr(c.category.title()),
                shortcut: self.cmds.shortcut_label(i),
                disabled: c.is_enabled(self).err().map(tr),
            })
            .collect();
        match p.show(ctx, &items, &self.settings.recent_commands) {
            PaletteOutcome::None => self.cmds.palette = Some(p),
            PaletteOutcome::Close => self.focus_editor = true,
            PaletteOutcome::Disabled(msg) => {
                self.set_message(msg);
                self.cmds.palette = Some(p);
            }
            PaletteOutcome::Run(i) => {
                // Back to the editor unless the command focuses something
                // else (find bar, a dialog).
                self.focus_editor = true;
                let _ = self.run_index(ctx, i, Source::Palette);
                if self.focus_find || self.dialog.is_some() {
                    self.focus_editor = false;
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // "Atajos de teclado" dialog
    // ------------------------------------------------------------------

    fn save_keybindings(&mut self, d: &mut KbDialog) {
        if let Err(e) = self.cmds.overrides.save() {
            d.note = Some(format!(
                "No se pudo guardar {}: {e}",
                keybindings::FILE_NAME
            ));
        }
        self.cmds.rebuild_keymap();
    }

    fn assign_chord(&mut self, i: usize, ch: Chord, add: bool, d: &mut KbDialog) {
        let reg = self.cmds.reg.clone();
        let c = &reg.commands()[i];
        if let Some(owner) = reserved_owner(&ch).filter(|o| *o != c.id) {
            d.note = Some(format!(
                "{} está reservado para el portapapeles ({owner})",
                ch.label()
            ));
            return;
        }
        let mut list = if add {
            self.cmds.keymap.chords[i].clone()
        } else {
            Vec::new()
        };
        if !list.contains(&ch) {
            list.push(ch);
        }
        d.note = None;
        if let Some(j) = self.cmds.keymap.owner(ch).filter(|&j| j != i) {
            let mut other = self.cmds.keymap.chords[j].clone();
            other.retain(|x| *x != ch);
            let seqs = self.cmds.keymap.seqs[j].clone();
            self.cmds
                .overrides
                .set_all(reg.commands()[j].id, &other, &seqs);
            d.note = Some(format!(
                "{} se ha quitado de «{}»",
                ch.label(),
                reg.commands()[j].name
            ));
        }
        let seqs = self.cmds.keymap.seqs[i].clone();
        self.cmds.overrides.set_all(c.id, &list, &seqs);
        self.save_keybindings(d);
    }

    /// Adds the two-stroke shortcut `q` to command `i` (taken from any
    /// other command that had it).
    fn assign_seq(&mut self, i: usize, q: Seq, d: &mut KbDialog) {
        let reg = self.cmds.reg.clone();
        let c = &reg.commands()[i];
        d.note = None;
        if let Some(j) = self.cmds.keymap.owner(q[0]) {
            d.note = Some(format!(
                "{} ya es el atajo de «{}»: no puede ser la primera pulsación",
                q[0].label(),
                reg.commands()[j].name
            ));
            return;
        }
        if let Some(j) = self.cmds.keymap.seq_owner(q).filter(|&j| j != i) {
            let mut other = self.cmds.keymap.seqs[j].clone();
            other.retain(|x| *x != q);
            let chords = self.cmds.keymap.chords[j].clone();
            self.cmds
                .overrides
                .set_all(reg.commands()[j].id, &chords, &other);
            d.note = Some(format!(
                "{} se ha quitado de «{}»",
                seq_label(&q),
                reg.commands()[j].name
            ));
        }
        let mut seqs = self.cmds.keymap.seqs[i].clone();
        if !seqs.contains(&q) {
            seqs.push(q);
        }
        let chords = self.cmds.keymap.chords[i].clone();
        self.cmds.overrides.set_all(c.id, &chords, &seqs);
        self.save_keybindings(d);
    }

    /// Returns false when the dialog closes.
    pub(super) fn keybindings_dialog(&mut self, ctx: &Context, d: &mut KbDialog) -> bool {
        let reg = self.cmds.reg.clone();
        // Capture of the next key chord (before anything else sees it).
        let capturing = d.capture.is_some() || d.seq_capture.is_some();
        if let Some((i, add)) = d.capture {
            if let Some(got) = capture_chord(ctx) {
                d.capture = None;
                if let Some(ch) = got {
                    self.assign_chord(i, ch, add, d);
                }
            }
            ctx.request_repaint();
        }
        if let Some((i, first)) = d.seq_capture {
            if let Some(got) = capture_chord(ctx) {
                match (got, first) {
                    (None, _) => d.seq_capture = None,
                    (Some(ch), None) => d.seq_capture = Some((i, Some(ch))),
                    (Some(ch), Some(f)) => {
                        d.seq_capture = None;
                        self.assign_seq(i, [f, ch], d);
                    }
                }
            }
            ctx.request_repaint();
        }

        let mut close = false;
        let mut action: Option<(usize, KbAction)> = None;
        let r = egui::Modal::new(egui::Id::unique("keybindings")).show(ctx, |ui| {
            ui.set_width(760.0);
            ui.heading(crate::i18n::tr("Atajos de teclado"));
            if let Some(p) = keybindings::path() {
                ui.label(
                    RichText::new(format!("Se guardan en {}", p.display()))
                        .small()
                        .weak(),
                );
            }
            let warns = &self.cmds.keymap.warnings;
            if !warns.is_empty() {
                egui::CollapsingHeader::new(
                    RichText::new(format!("Avisos ({})", warns.len()))
                        .color(ui.visuals().warn_fg_color),
                )
                .default_open(true)
                .show(ui, |ui| {
                    for w in warns {
                        ui.label(RichText::new(w).small());
                    }
                });
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label("Filtrar:");
                let te = ui.add(
                    TextEdit::singleline(&mut d.filter)
                        .id_salt("kb-filter")
                        .desired_width(300.0)
                        .hint_text("nombre, id o atajo"),
                );
                if !d.focused {
                    te.request_focus();
                    d.focused = true;
                }
            });
            if let Some(n) = &d.note {
                ui.label(RichText::new(n).color(ui.visuals().warn_fg_color));
            }
            ui.add_space(4.0);
            egui::ScrollArea::vertical()
                .max_height(420.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    egui::Grid::new("kb-grid")
                        .num_columns(3)
                        .striped(true)
                        .spacing([12.0, 4.0])
                        .show(ui, |ui| {
                            for (i, c) in reg.commands().iter().enumerate() {
                                let labels = self.cmds.all_labels(i);
                                if !d.filter.trim().is_empty()
                                    && fuzzy::score(
                                        &d.filter,
                                        &[
                                            &Haystack::new(c.name),
                                            &Haystack::new(c.id),
                                            &Haystack::new(&labels),
                                        ],
                                    )
                                    .is_none()
                                {
                                    continue;
                                }
                                ui.vertical(|ui| {
                                    ui.label(c.name);
                                    ui.label(
                                        RichText::new(format!("{} · {}", c.category.title(), c.id))
                                            .small()
                                            .weak(),
                                    );
                                });
                                let user = self.cmds.keymap.user[i];
                                let mut text = RichText::new(if labels.is_empty() {
                                    "—".to_string()
                                } else {
                                    labels
                                });
                                if user {
                                    text = text.strong();
                                }
                                ui.label(text).on_hover_text(if user {
                                    "Personalizado"
                                } else {
                                    "Predeterminado"
                                });
                                ui.horizontal(|ui| {
                                    if d.capture.is_some_and(|(ci, _)| ci == i) {
                                        ui.label(
                                            RichText::new("Pulsa la combinación… (Esc cancela)")
                                                .color(ui.visuals().selection.stroke.color),
                                        );
                                        return;
                                    }
                                    if let Some((_, first)) =
                                        d.seq_capture.filter(|(ci, _)| *ci == i)
                                    {
                                        let t = match first {
                                            None => "Pulsa la primera combinación… (Esc cancela)"
                                                .to_string(),
                                            Some(f) => format!(
                                                "{}, pulsa la segunda… (Esc cancela)",
                                                f.label()
                                            ),
                                        };
                                        ui.label(
                                            RichText::new(t)
                                                .color(ui.visuals().selection.stroke.color),
                                        );
                                        return;
                                    }
                                    let idle = d.capture.is_none() && d.seq_capture.is_none();
                                    if ui.add_enabled(idle, Button::new("Cambiar")).clicked() {
                                        action = Some((i, KbAction::Capture(false)));
                                    }
                                    if ui.add_enabled(idle, Button::new("Añadir")).clicked() {
                                        action = Some((i, KbAction::Capture(true)));
                                    }
                                    if ui
                                        .add_enabled(idle, Button::new("Dos pulsaciones"))
                                        .on_hover_text(
                                            "Añade un atajo de dos pulsaciones (p. ej. Ctrl+K, Ctrl+C)",
                                        )
                                        .clicked()
                                    {
                                        action = Some((i, KbAction::CaptureSeq));
                                    }
                                    let has = !self.cmds.keymap.chords[i].is_empty()
                                        || !self.cmds.keymap.seqs[i].is_empty();
                                    if ui.add_enabled(idle && has, Button::new("Quitar")).clicked()
                                    {
                                        action = Some((i, KbAction::Clear));
                                    }
                                    if ui
                                        .add_enabled(idle && user, Button::new("Restablecer"))
                                        .clicked()
                                    {
                                        action = Some((i, KbAction::Reset));
                                    }
                                });
                                ui.end_row();
                            }
                        });
                });
            ui.add_space(6.0);
            ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                if ui.button("Cerrar").clicked() {
                    close = true;
                }
                if ui
                    .add_enabled(
                        d.capture.is_none() && d.seq_capture.is_none(),
                        Button::new("Restablecer todos"),
                    )
                    .clicked()
                {
                    action = Some((usize::MAX, KbAction::ResetAll));
                }
            });
        });
        if let Some((i, a)) = action {
            match a {
                KbAction::Capture(add) => {
                    d.capture = Some((i, add));
                    d.note = None;
                }
                KbAction::CaptureSeq => {
                    d.seq_capture = Some((i, None));
                    d.note = None;
                }
                KbAction::Clear => {
                    self.cmds.overrides.set_all(reg.commands()[i].id, &[], &[]);
                    self.save_keybindings(d);
                }
                KbAction::Reset => {
                    self.cmds.overrides.reset(reg.commands()[i].id);
                    self.save_keybindings(d);
                }
                KbAction::ResetAll => {
                    self.cmds.overrides.reset_all();
                    self.save_keybindings(d);
                }
            }
        }
        if close
            || (!capturing && d.capture.is_none() && d.seq_capture.is_none() && r.should_close())
        {
            self.focus_editor = true;
            return false;
        }
        true
    }
}

enum KbAction {
    Capture(bool),
    CaptureSeq,
    Clear,
    Reset,
    ResetAll,
}

#[derive(Default)]
pub(super) struct KbDialog {
    filter: String,
    /// Command being rebound, and whether the chord is added (vs replaces).
    capture: Option<(usize, bool)>,
    /// Command getting a two-stroke shortcut, and its first chord once
    /// typed.
    seq_capture: Option<(usize, Option<Chord>)>,
    note: Option<String>,
    focused: bool,
}

/// Takes the first key chord typed this frame (removing the input events
/// so nothing else reacts): `Some(None)` = Esc (cancel), `None` = nothing
/// typed yet. Clipboard shortcuts arrive as clipboard events, not keys.
fn capture_chord(ctx: &Context) -> Option<Option<Chord>> {
    ctx.input_mut(|inp| {
        let mut got = None;
        inp.events.retain(|ev| {
            if got.is_some() {
                return !matches!(ev, Event::Text(_) | Event::Key { .. });
            }
            match ev {
                Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    if *key == Key::Escape && modifiers.is_none() {
                        got = Some(None);
                    } else if !is_modifier_key(*key) {
                        got = Some(Some(Chord::from_event(*key, *modifiers)));
                    }
                    false
                }
                Event::Copy => {
                    got = Some(Some(Chord::from_event(Key::C, Modifiers::COMMAND)));
                    false
                }
                Event::Cut => {
                    got = Some(Some(Chord::from_event(Key::X, Modifiers::COMMAND)));
                    false
                }
                Event::Paste(_) => {
                    got = Some(Some(Chord::from_event(Key::V, Modifiers::COMMAND)));
                    false
                }
                Event::Text(_) | Event::Key { .. } => false,
                _ => true,
            }
        });
        got
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_registry_is_consistent() {
        let r = build_registry();
        // Every id is namespaced and unique (add() would panic otherwise).
        for c in r.commands() {
            assert!(c.id.contains('.'), "{}", c.id);
            assert!(!c.name.is_empty());
        }
        // The default shortcuts do not conflict with each other.
        let km = resolve(&r, &Overrides::default());
        assert!(km.warnings.is_empty(), "{:?}", km.warnings);
        // The old hard-coded shortcuts are all there.
        for (k, id) in [
            ("Ctrl+N", "file.new"),
            ("Ctrl+O", "file.open"),
            ("Ctrl+S", "file.save"),
            ("Ctrl+Shift+S", "file.save_as"),
            ("Ctrl+W", "file.close_tab"),
            ("Ctrl+F", "search.find"),
            ("Ctrl+H", "search.replace"),
            ("Ctrl+G", "search.goto_line"),
            ("F3", "search.find_next"),
            ("Shift+F3", "search.find_prev"),
            ("Ctrl+Alt+F", "search.find_all"),
            ("F8", "search.next_result"),
            ("Shift+F8", "search.prev_result"),
            ("Ctrl+Plus", "view.zoom_in"),
            ("Ctrl+=", "view.zoom_in"),
            ("Ctrl+Minus", "view.zoom_out"),
            ("Ctrl+0", "view.zoom_reset"),
            ("Ctrl+Tab", "window.next_tab"),
            ("Ctrl+Shift+Tab", "window.prev_tab"),
            ("Ctrl+Z", "edit.undo"),
            ("Ctrl+Y", "edit.redo"),
            ("Ctrl+Shift+Z", "edit.redo"),
            ("Ctrl+A", "edit.select_all"),
            ("Ctrl+C", "edit.copy"),
            ("Ctrl+X", "edit.cut"),
            ("Ctrl+V", "edit.paste"),
            ("Insert", "edit.toggle_overwrite"),
            ("Ctrl+Shift+P", "tools.command_palette"),
            // 0.4.0 decisions (docs/keymap.md).
            ("Ctrl+D", "edit.add_next_occurrence"),
            ("Ctrl+Shift+D", "edit.duplicate_line"),
            ("Alt+F3", "edit.select_all_occurrences"),
            ("Ctrl+Alt+Up", "edit.add_caret_above"),
            ("Ctrl+Alt+Down", "edit.add_caret_below"),
            ("Alt+Shift+Left", "edit.column_select_left"),
            ("Escape", "edit.escape"),
            ("Alt+Up", "edit.move_line_up"),
            ("Alt+Down", "edit.move_line_down"),
            ("Ctrl+Shift+K", "edit.delete_line"),
            ("Ctrl+/", "edit.toggle_comment"),
            ("Ctrl+U", "convert.lower"),
            ("Ctrl+Shift+U", "convert.upper"),
            ("Ctrl+Shift+F", "grep.find"),
            ("Ctrl+Shift+H", "grep.replace"),
            ("F4", "grep.next"),
            ("Ctrl+Alt+D", "datos.panel"),
            ("Shift+F4", "grep.prev"),
        ] {
            let i = km.lookup(Chord::parse(k).unwrap());
            assert_eq!(i.map(|i| r.commands()[i].id), Some(id), "{k}");
        }
    }

    /// Every command of the feature tables is in the registry.
    #[test]
    fn feature_commands_are_all_registered() {
        let r = build_registry();
        let grep = crate::grep_ui::grep_commands();
        let records = crate::json_panel::records_commands();
        let ids = crate::editor::multisel::multisel_commands()
            .iter()
            .map(|c| c.id)
            .chain(crate::transforms_ui::commands().iter().map(|c| c.id))
            .chain(grep.iter().map(|c| c.id))
            .chain(records.iter().map(|c| c.id));
        let mut n = 0;
        for id in ids {
            assert!(r.get(id).is_some(), "{id}");
            n += 1;
        }
        assert!(crate::transforms_ui::commands().len() >= 61);
        assert!(n >= 61 + 9 + 6 + 6);
        // The transforms fill the Convertir menu.
        let conv = r.menu_tree(Menu::Convertir).len();
        assert!(conv >= 7, "{conv}");
    }

    /// Keys the editor handles itself (caret movement, selection, deletion,
    /// Enter, Tab) are never taken by a default shortcut: a clash with them
    /// would silently break typing, so it fails here.
    #[test]
    fn editor_keys_are_not_shadowed() {
        let r = build_registry();
        let km = resolve(&r, &Overrides::default());
        let mut reserved = Vec::new();
        for k in [
            Key::ArrowLeft,
            Key::ArrowRight,
            Key::ArrowUp,
            Key::ArrowDown,
            Key::Home,
            Key::End,
        ] {
            for (ctrl, shift) in [(false, false), (false, true), (true, false), (true, true)] {
                reserved.push(Chord::new(ctrl, false, shift, k));
            }
        }
        for k in [Key::PageUp, Key::PageDown, Key::Enter, Key::Tab] {
            reserved.push(Chord::new(false, false, false, k));
            reserved.push(Chord::new(false, false, true, k));
        }
        for k in [Key::Backspace, Key::Delete] {
            reserved.push(Chord::new(false, false, false, k));
            reserved.push(Chord::new(true, false, false, k));
        }
        for ch in reserved {
            if let Some(i) = km.lookup(ch) {
                panic!(
                    "{} lo usa «{}» pero es del editor",
                    ch.label(),
                    r.commands()[i].id
                );
            }
            assert!(
                !km.is_prefix(ch),
                "{} empieza una secuencia pero es del editor",
                ch.label()
            );
        }
        // Two-stroke shortcuts: every default prefix is free as a single
        // shortcut (a sequence never hides a key) and is only Ctrl+K.
        for (i, c) in r.commands().iter().enumerate() {
            for q in &c.seqs {
                assert_eq!(
                    km.lookup(q[0]),
                    None,
                    "{}: la primera pulsación de {} es otro atajo",
                    c.id,
                    seq_label(q)
                );
                assert_eq!(q[0], Chord::parse("Ctrl+K").unwrap(), "{}", c.id);
                assert_eq!(km.lookup_seq(*q), Some(i), "{}", c.id);
            }
        }
    }

    /// The table of default shortcuts in Spanish (docs/keymap.md).
    fn keymap_markdown() -> String {
        let r = build_registry();
        let km = resolve(&r, &Overrides::default());
        // Menu path of every command: "Menú › Submenú".
        let mut place = vec![String::new(); r.commands().len()];
        fn walk(nodes: &[MenuNode], path: &str, place: &mut [String]) {
            for n in nodes {
                match n {
                    MenuNode::Command(i) => place[*i] = path.to_string(),
                    MenuNode::Submenu(name, items) => {
                        walk(items, &format!("{path} › {name}"), place)
                    }
                    _ => {}
                }
            }
        }
        for m in Menu::ALL {
            walk(&r.menu_tree(m), m.title(), &mut place);
        }
        let esc = |s: &str| s.replace('|', "\\|");
        let mut out = String::from(KEYMAP_HEADER);
        out += "| Id | Nombre | Atajo | Menú |\n|---|---|---|---|\n";
        let windows_only = |id: &str| WINDOWS_ONLY_COMMANDS.iter().any(|w| w.0 == id);
        for (i, c) in r.commands().iter().enumerate() {
            // Registered or not on this platform: written from the list.
            if windows_only(c.id) {
                continue;
            }
            let mut keys: Vec<String> = km.chords[i].iter().map(|k| format!("`{k}`")).collect();
            keys.extend(
                km.seqs[i]
                    .iter()
                    .map(|q| format!("`{}`", crate::commands::seq_string(q))),
            );
            if let Some(h) = c.hint {
                keys.push(format!("`{h}` (sistema)"));
            }
            let keys = if keys.is_empty() {
                "—".to_string()
            } else {
                keys.join(", ")
            };
            let menu = if place[i].is_empty() && !c.in_palette {
                "— (solo atajo)".to_string()
            } else if place[i].is_empty() {
                format!("— (paleta, {})", c.category.title())
            } else {
                place[i].clone()
            };
            out += &format!(
                "| `{}` | {} | {} | {} |\n",
                c.id,
                esc(c.name),
                esc(&keys),
                esc(&menu)
            );
        }
        for (id, name, menu) in WINDOWS_ONLY_COMMANDS {
            out += &format!(
                "| `{id}` | {} | — | {} (solo Windows) |
",
                esc(name),
                esc(menu)
            );
        }
        out
    }

    /// The Windows-only rows of docs/keymap.md describe the registered
    /// commands: same name and menu, no default shortcut.
    #[cfg(windows)]
    #[test]
    fn windows_only_commands_match_the_registry() {
        let r = build_registry();
        let km = resolve(&r, &Overrides::default());
        let mut place = std::collections::HashMap::new();
        fn walk(
            nodes: &[MenuNode],
            path: &str,
            place: &mut std::collections::HashMap<usize, String>,
        ) {
            for n in nodes {
                match n {
                    MenuNode::Command(i) => {
                        place.insert(*i, path.to_string());
                    }
                    MenuNode::Submenu(name, items) => {
                        walk(items, &format!("{path} › {name}"), place)
                    }
                    _ => {}
                }
            }
        }
        for m in Menu::ALL {
            walk(&r.menu_tree(m), m.title(), &mut place);
        }
        for (id, name, menu) in WINDOWS_ONLY_COMMANDS {
            // The plug-in host is a cargo feature (on by default).
            if id.starts_with("plugins.") && !cfg!(feature = "emeditor-plugins") {
                continue;
            }
            let i = r
                .commands()
                .iter()
                .position(|c| c.id == *id)
                .unwrap_or_else(|| panic!("{id} no está registrado"));
            let c = &r.commands()[i];
            assert_eq!(c.name, *name, "{id}");
            assert_eq!(place.get(&i).map(String::as_str), Some(*menu), "{id}");
            assert!(km.chords[i].is_empty() && c.hint.is_none(), "{id}");
        }
    }

    const KEYMAP_HEADER: &str = "# Atajos de teclado predeterminados\n\
\n\
Tabla generada a partir del registro de comandos (`crates/app/src/app_commands.rs`,\n\
prueba `keymap_doc_is_up_to_date`). Para regenerarla:\n\
`MYEDIT_WRITE_KEYMAP=1 cargo test -p myedit-app keymap_doc`.\n\
\n\
Todos los atajos se pueden cambiar en *Herramientas › Atajos de teclado…*\n\
(se guardan en `keybindings.json`). Los comandos sin menú están en la paleta\n\
de comandos (`Ctrl+Shift+P`).\n\
\n\
En Windows la tecla AltGr llega como `Ctrl+Alt`: un atajo propio\n\
`Ctrl+Alt+<tecla>` cuya tecla escribe un carácter con AltGr en la\n\
distribución de teclado actual (en español, por ejemplo, `Ctrl+Alt+E` es `€`\n\
y `Ctrl+Alt+2` es `@`) puede impedir escribir ese carácter. Al asignarlo se\n\
avisa (barra de estado y diálogo de atajos); los atajos predeterminados con\n\
`Ctrl+Alt` usan teclas que no escriben nada con AltGr en español.\n\
\n\
## Decisiones de 0.4.0\n\
\n\
- `Ctrl+D` añade la siguiente coincidencia a la selección (selección múltiple);\n\
  `Ctrl+Shift+D` duplica la línea.\n\
- `Ctrl+Shift+F` es *Buscar en archivos* y `Ctrl+Shift+H` *Reemplazar en\n\
  archivos*; *Buscar todas* pasa a `Ctrl+Alt+F`. `F4` / `Shift+F4` recorren los\n\
  resultados en archivos (`F8` / `Shift+F8` siguen siendo los de *Buscar todas*).\n\
- `Esc` en el editor es un único comando (`edit.escape`): con varias selecciones\n\
  deja solo la principal; si no, cierra la barra de búsqueda. *Dejar solo la\n\
  selección principal* y *Cerrar la barra de búsqueda* siguen en la paleta sin\n\
  atajo propio.\n\
- `Alt+Arriba` / `Alt+Abajo` mueven líneas; `Ctrl+Alt+Arriba` / `Ctrl+Alt+Abajo`\n\
  añaden cursores; `Alt+Mayús+flechas` hacen selección en columna.\n\
- El panel de datos (JSON, CSV/TSV, volcados SQL) se abre y cierra con
  `Ctrl+Alt+D` (`datos.panel`; la rama proponía `Ctrl+Shift+D`, que es
  *Duplicar línea*). Sus acciones están en *Herramientas › Datos*.
- `Ctrl+Intro` / `Ctrl+Mayús+Intro` insertan una línea vacía debajo / encima.\n\
- Archivos y sesiones (0.5.0): `Ctrl+Mayús+T` reabre la última pestaña cerrada,\n\
  `Ctrl+Mayús+V` abre el historial del portapapeles, `Ctrl+Mayús+W` cierra todas\n\
  (menos las fijadas), `Ctrl+Alt+S` guarda todo, `F5` inserta fecha y hora,\n\
  `Ctrl+Mayús+G` repite el último comando, `Ctrl+,` abre *Preferencias* y\n\
  `Ctrl+Mayús+O` busca en ellas, `Alt+Mayús+E` abre la carpeta del archivo.\n\
- Macros: `Ctrl+Mayús+R` inicia o detiene la grabación, como en EmEditor;\n\
  *Ejecutar la macro actual* es `Alt+Mayús+P` porque `Ctrl+Mayús+P` (el de\n\
  EmEditor) es la paleta de comandos; la vista previa pasa a `Alt+Mayús+V`\n\
  para dejar `Ctrl+Mayús+R` a la grabación.\n\
- Código (LSP, 0.6.0) respeta los atajos de 0.5.0: *Cambiar el nombre del\n\
  símbolo* es `Mayús+F6` (`F2` es *Marcador siguiente*), *Buscar referencias*\n\
  `Alt+Mayús+F12` (`Mayús+F12` quita la división), *Ir a un símbolo del\n\
  documento* `Alt+Mayús+O` (`Ctrl+Mayús+O` busca en las preferencias),\n\
  *Información del símbolo* `Ctrl+Mayús+I` (`Ctrl+I` es el código del\n\
  carácter), *Problemas* `Alt+Mayús+M` (`Ctrl+Mayús+M` pliega todo) y\n\
  *Problema siguiente / anterior* `Alt+F8` / `Alt+Mayús+F8` (ningún\n\
  comando de 0.5.0 los usa).\n\
- Explorador y Git (0.6.0): `Ctrl+Mayús+E` abre el explorador de archivos,\n\
  como en VS Code (el panel de documentos abiertos queda sin atajo, en *Ver*\n\
  y en la paleta); el panel de Git es `Alt+Mayús+G` porque `Ctrl+Mayús+G`\n\
  repite el último comando.\n\
- Selección, navegación y edición de líneas (0.7.0) usan teclas libres:\n\
  `Ctrl+L` selecciona la línea (repetido, añade la siguiente); `Ctrl+F8` y\n\
  `Ctrl+Mayús+F8` son los modos de selección normal y en columna (`F8` /\n\
  `Mayús+F8` siguen siendo resultado siguiente / anterior y `Alt+F8` el\n\
  problema siguiente); `Alt+Mayús+I` pone cursores al final de las líneas\n\
  seleccionadas; `Alt+Izquierda` / `Alt+Derecha` son *Atrás* / *Adelante*;\n\
  `Ctrl+Q` vuelve a la última posición editada; `Ctrl+RePág` / `Ctrl+AvPág`\n\
  van al principio / final de la ventana; `Ctrl+Mayús+Supr` /\n\
  `Ctrl+Mayús+Retroceso` borran hasta el final / el principio de la línea;\n\
  `Ctrl+'` y `` Ctrl+` `` ponen acento agudo / grave en la siguiente letra.\n\
  `Tab` / `Mayús+Tab` con varias líneas seleccionadas sangran / quitan la\n\
  sangría. El resto (seleccionar palabra, quitar la primera / última\n\
  selección, intercambiar extremos, invertir, movimientos lógicos, copiado y\n\
  pegado especial, saltos en los puntos de ajuste, Base64 de archivos,\n\
  comprobación de caracteres, nombres universales) queda sin atajo, en los\n\
  menús y en la paleta (`Ctrl+Mayús+P`).\n\
- Cada macro de la carpeta de macros es un\n\
  comando `macro.user.<nombre>` al que se le puede asignar un atajo.\n\
- `Ctrl+Shift+A` abre y cierra el *Panel de IA* (`ai.panel`); estaba libre. Los\n\
  comandos de IA que necesitan una conexión no aparecen en menús, paleta ni\n\
  atajos hasta que se conecta una IA (*Herramientas › IA › Conectar IA…*).\n\
- Comparar (0.6.0): `Alt+F5` / `Alt+Mayús+F5` recorren las diferencias (como\n\
  *Ir al cambio siguiente* de VS Code; `F7` / `Mayús+F7` son del corrector\n\
  ortográfico, como en Office) y `Ctrl+F7` / `Ctrl+Mayús+F7` los caracteres\n\
  cambiados.\n\
  *Volver a comparar* no tiene atajo (`F5` ya inserta fecha y hora).\n\
- Ningún atajo predeterminado se repite ni ocupa las teclas propias del editor\n\
  (flechas, Inicio/Fin, RePág/AvPág, Retroceso, Supr, Intro, Tab, con Mayús o\n\
  Ctrl): lo comprueban las pruebas `app_registry_is_consistent` y\n\
  `editor_keys_are_not_shadowed`.\n\
\n\
## Decisiones de 0.8.0 (personalización)\n\
\n\
- Atajos de dos pulsaciones: `Ctrl+K` estaba libre y es la única primera\n\
  pulsación predeterminada (`Ctrl+K, Ctrl+C` comenta, `Ctrl+K, Ctrl+U`\n\
  descomenta, como en Visual Studio; `Ctrl+K, M` abre el *Menú de\n\
  usuario*). Tras `Ctrl+K` la barra de estado espera la segunda tecla (`Esc`\n\
  cancela). Una primera pulsación que también es un atajo propio sigue\n\
  siendo ese atajo y la secuencia no se usa (aviso), así que una secuencia\n\
  nunca tapa una tecla; lo comprueban `editor_keys_are_not_shadowed` y las\n\
  pruebas de `keybindings.rs`. En `keybindings.json` se escriben\n\
  `\"Ctrl+K, Ctrl+C\"`.\n\
- `Mayús+F10` abre el menú contextual del editor (estaba libre; `F10` es el\n\
  salto a etiqueta). Barra de herramientas, barra de funciones, barras\n\
  personalizadas, idioma, mosaico y cascada no tienen atajo: están en los\n\
  menús y en la paleta.\n\
\n\
## Decisiones de 0.8.0 (resto)\n\
\n\
- Menús: como mucho 20 entradas por nivel (prueba `menu_levels_are_short`);\n\
  lo menos usado pasa a submenús temáticos y todo menú o submenú más alto que\n\
  la ventana se desplaza. Ningún comando pierde su entrada\n\
  (`every_menu_entry_is_kept`); `Ctrl+Shift+P` sigue listándolos todos.\n\
- Hasta 4 grupos de pestañas (en columnas, filas, mosaico o cascada); los\n\
  diseños guardados recuerdan cuántos grupos y su disposición.\n\
- Inglés: el catálogo `i18n/en.tsv` está indexado por el texto español; la\n\
  prueba `every_text_has_english` exige traducción para todos los menús,\n\
  submenús, nombres de comando, descripciones y textos `tr(\"…\")`.\n\
- Tipos de archivo (`tools.file_types`): valores por extensión que mandan\n\
  sobre los generales mientras la pestaña tiene ese archivo (tabulación,\n\
  ajuste, resaltado); la codificación solo se aplica al abrir archivos sin\n\
  BOM y el fin de línea y la codificación solo a documentos vacíos.\n\
- Sincronizar ajustes: copia simple de `settings.json` y `keybindings.json`\n\
  a una carpeta (sin servicios en la nube), comparando por SHA-256 con el\n\
  estado de la última sincronización; si cambiaron los dos lados se pregunta\n\
  mostrando las fechas. La clave `sync` (la carpeta, propia de cada equipo)\n\
  no se copia.\n\
- Comparar: ajuste de línea con las filas alineadas (cada fila tan alta como\n\
  la más alta de los dos lados); comparar en hexadecimal hasta 16 MB por\n\
  lado (volcados en memoria); el plegado no se usa al comparar (las filas\n\
  alineadas muestran todas las líneas).\n\
- Macros: se incluyen Sum, WrapTags, IPTip y ValidateXml propias\n\
  (`macro.install_samples`). Sin VBScript: no hay intérprete propio y My\n\
  Edit nunca ejecuta Windows Script Host. La tabla de identificadores EEID\n\
  es una sola para macros y plug-ins.\n\
- Todos los comandos nuevos que escriben en disco, abren archivos o\n\
  guardan ajustes piden aprobación cuando los lanza la IA.\n\
\n\
## Decisiones de 0.5.0 (líneas: filtro, marcadores, plegado)\n\
\n\
- *Filtro* es `Ctrl+Shift+J` (`Ctrl+Shift+D`, el de EmEditor, es *Duplicar\n\
  línea*).\n\
- Marcadores como en EmEditor: `Ctrl+F2` pone o quita, `F2` / `Shift+F2`\n\
  recorren (dando la vuelta) y `Ctrl+Shift+F2` los quita todos;\n\
  `Alt+F2` / `Alt+Shift+F2` pasan por los de todas las pestañas.\n\
- Plegado: `Ctrl+M` pliega o despliega el bloque del cursor y\n\
  `Ctrl+Shift+M` pliega todo o despliega todo. Ir al bloque siguiente /\n\
  anterior es `Alt+AvPág` / `Alt+RePág` (`Alt+Abajo` / `Alt+Arriba` mueven\n\
  líneas).\n\
- Marcadores de palabras: `F9` marca o desmarca la palabra del cursor,\n\
  `Shift+F9` los quita todos. `Ctrl+F3` / `Ctrl+Shift+F3` buscan la palabra\n\
  del cursor.\n\
\n";

    #[test]
    fn keymap_doc_is_up_to_date() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/keymap.md");
        let want = keymap_markdown();
        if std::env::var_os("MYEDIT_WRITE_KEYMAP").is_some() {
            std::fs::write(&path, &want).unwrap();
        }
        let have = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .replace("\r\n", "\n");
        assert!(
            have == want,
            "docs/keymap.md está desactualizado: MYEDIT_WRITE_KEYMAP=1 cargo test -p myedit-app keymap_doc"
        );
    }

    #[test]
    fn all_menus_exist_in_order() {
        let r = build_registry();
        let titles: Vec<&str> = Menu::ALL.iter().map(|m| m.title()).collect();
        assert_eq!(
            titles,
            [
                "Archivo",
                "Editar",
                "Buscar",
                "Ver",
                "Convertir",
                "CSV",
                "Herramientas",
                "Macros",
                "Ventana",
                "Ayuda"
            ]
        );
        for m in Menu::ALL {
            assert!(!r.menu_tree(m).is_empty(), "{m:?}");
        }
    }
}
