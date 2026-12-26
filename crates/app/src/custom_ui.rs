//! Interface customisation (0.8.0, EmEditor parity, coverage-audit rows
//! 138, 178, 182 and 189): the main toolbar, the function bar, custom
//! toolbars, the editor's context menu, user menus, commands hidden from
//! the menus, the "Personalizar barras y menús" dialog and the interface
//! language. Child module of `app`; the lists live in `settings.ui`
//! ([`crate::uicfg::UiSettings`]).

use eframe::egui::{self, Button, Context, Key, Pos2, RichText, TextEdit, Ui};

use super::app_commands::{AppRegistry, Source};
use super::menu_layout::menu_scroll;
use super::MyEditApp;
use crate::commands::{Chord, Command, Menu, Scope};
use crate::i18n::tr;
use crate::uicfg::{self, CommandList, Language, UiSettings, MAX_BARS, SEPARATOR};

/// A popup menu of command lists (context menu, user menu).
pub(super) struct Popup {
    pos: Pos2,
    kind: PopupKind,
    /// Frames since it opened (the click that opened it is not a click
    /// outside).
    age: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PopupKind {
    Context,
    User,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Toolbar,
    Bars,
    Context,
    UserMenus,
    Hidden,
}

/// "Personalizar barras y menús…": edits a copy of the settings.
pub(super) struct Customize {
    work: UiSettings,
    tab: Tab,
    filter: String,
    /// Selected custom bar / user menu.
    bar: usize,
    menu: usize,
}

#[derive(Default)]
pub(super) struct CuiState {
    pub popup: Option<Popup>,
    pub dialog: Option<Box<Customize>>,
    /// Ids of the toolbar buttons drawn last frame (e2e checks).
    pub drawn: Vec<&'static str>,
    /// The language applied to the i18n switch.
    applied: Option<Language>,
}

/// Short label of a toolbar button.
fn short_label(id: &str, name: &'static str) -> String {
    let s = match id {
        "file.new" => "Nuevo",
        "file.open" => "Abrir",
        "file.save" => "Guardar",
        "file.save_all" => "Guardar todo",
        "file.print" => "Imprimir",
        "edit.undo" => "Deshacer",
        "edit.redo" => "Rehacer",
        "edit.cut" => "Cortar",
        "edit.copy" => "Copiar",
        "edit.paste" => "Pegar",
        "search.find" => "Buscar",
        "search.replace" => "Reemplazar",
        "grep.find" => "En archivos",
        "view.word_wrap" => "Ajuste",
        "view.show_whitespace" => "Espacios",
        "window.split_horizontal" => "Dividir",
        "tools.command_palette" => "Comandos",
        _ => "",
    };
    let s = if s.is_empty() { name } else { s };
    let s = tr(s).trim_end_matches('…');
    if s.chars().count() > 18 {
        let cut: String = s.chars().take(17).collect();
        format!("{cut}…")
    } else {
        s.to_string()
    }
}

pub(super) fn register(r: &mut AppRegistry) {
    let v = Menu::Ver;
    r.add(
        Command::new(
            "view.toolbar",
            "Barra de herramientas",
            v,
            |a: &mut MyEditApp, ctx| {
                a.settings.ui.toolbar = !a.settings.ui.toolbar;
                a.mark_settings(ctx.input(|i| i.time));
            },
        )
        .checked(|a| a.settings.ui.toolbar)
        .menu(48)
        .submenu("Barras"),
    );
    r.add(
        Command::new(
            "view.function_bar",
            "Barra de funciones",
            v,
            |a: &mut MyEditApp, ctx| {
                a.settings.ui.function_bar = !a.settings.ui.function_bar;
                a.mark_settings(ctx.input(|i| i.time));
            },
        )
        .checked(|a| a.settings.ui.function_bar)
        .tooltip("F1-F12 con los comandos de cada tecla (con Mayús, Ctrl o Alt pulsadas, los de esa combinación)")
        .menu(48)
        .submenu("Barras"),
    );
    r.add_widget(v, Some("Barras"), 49, draw_custom_bar_toggles);
    r.add(
        Command::new(
            "edit.context_menu",
            "Menú contextual",
            Menu::Editar,
            |a: &mut MyEditApp, ctx| {
                let pos = a.cui_caret_pos(ctx);
                a.cui_open(PopupKind::Context, pos);
            },
        )
        .keys(&["Shift+F10"])
        .scope(Scope::Editor)
        .tooltip("El menú del botón derecho del ratón (se cambia en Herramientas › Personalizar barras y menús)"),
    );
    let t = Menu::Herramientas;
    r.add(
        Command::new(
            "tools.user_menu",
            "Menú de usuario",
            t,
            |a: &mut MyEditApp, ctx| {
                if a.settings.ui.user_menus.iter().all(|m| m.items.is_empty()) {
                    a.set_message(
                        "No hay menús de usuario: créalos en Herramientas › Personalizar barras y menús",
                    );
                    return;
                }
                let pos = a.cui_caret_pos(ctx);
                a.cui_open(PopupKind::User, pos);
            },
        )
        .seqs(&["Ctrl+K, M"])
        .menu(12),
    );
    r.add(
        Command::new(
            "tools.customize",
            "Personalizar barras y menús…",
            t,
            |a: &mut MyEditApp, _| {
                a.cui.dialog = Some(Box::new(Customize {
                    work: a.settings.ui.clone(),
                    tab: Tab::Toolbar,
                    filter: String::new(),
                    bar: 0,
                    menu: 0,
                }));
            },
        )
        .menu(12),
    );
    for (id, name, lang) in [
        ("tools.language.es", "Idioma: español", Language::Es),
        ("tools.language.en", "Idioma: English", Language::En),
    ] {
        let f: fn(&mut MyEditApp, &Context) = match lang {
            Language::Es => |a, ctx| a.set_language(ctx, Language::Es),
            Language::En => |a, ctx| a.set_language(ctx, Language::En),
        };
        let checked: fn(&MyEditApp) -> bool = match lang {
            Language::Es => |a| a.settings.ui.language == Language::Es,
            Language::En => |a| a.settings.ui.language == Language::En,
        };
        r.add(
            Command::new(id, name, t, f)
                .radio(checked)
                .menu(12)
                .submenu("Idioma de la interfaz"),
        );
    }
}

/// Ver › Barras: a checkbox per custom toolbar.
fn draw_custom_bar_toggles(a: &mut MyEditApp, ui: &mut Ui) {
    if a.settings.ui.custom_bars.is_empty() {
        return;
    }
    let mut changed = false;
    for b in &mut a.settings.ui.custom_bars {
        let name = if b.name.is_empty() {
            tr("(sin nombre)")
        } else {
            b.name.as_str()
        };
        changed |= ui.checkbox(&mut b.shown, name).changed();
    }
    if changed {
        let now = ui.ctx().input(|i| i.time);
        a.mark_settings(now);
    }
}

impl MyEditApp {
    /// Applies the language setting to the i18n switch (once per change).
    pub(super) fn cui_frame(&mut self) {
        let l = self.settings.ui.language;
        if self.cui.applied != Some(l) {
            crate::i18n::set_language(l);
            self.cui.applied = Some(l);
        }
    }

    pub(super) fn set_language(&mut self, ctx: &Context, l: Language) {
        self.settings.ui.language = l;
        self.cui_frame();
        self.mark_settings(ctx.input(|i| i.time));
        self.set_message(match l {
            Language::Es => "Idioma de la interfaz: español",
            Language::En => "Interface language: English",
        });
    }

    pub(super) fn cui_modal_open(&self) -> bool {
        self.cui.dialog.is_some()
    }

    /// Where a keyboard-opened popup goes: the pointer if it is over the
    /// window, else the centre of the screen area.
    fn cui_caret_pos(&self, ctx: &Context) -> Pos2 {
        ctx.input(|i| i.pointer.latest_pos())
            .filter(|p| ctx.content_rect().contains(*p))
            .unwrap_or_else(|| ctx.content_rect().center())
    }

    pub(super) fn cui_open(&mut self, kind: PopupKind, pos: Pos2) {
        self.cui.popup = Some(Popup { pos, kind, age: 0 });
    }

    /// A right click in the editor at byte `off`: the caret goes there
    /// unless the click is inside a selection, then the context menu opens
    /// (not when the spelling popup took the click).
    pub(super) fn cui_right_click(&mut self, ctx: &Context, off: u64) {
        if self.settings.spell_enabled && self.ft_popup_open() {
            return;
        }
        let t = &mut self.tabs[self.active];
        let inside =
            t.ed.selection_ranges()
                .0
                .iter()
                .any(|r| !r.is_empty() && r.start <= off && off <= r.end);
        if !inside {
            t.ed.set_caret(&mut t.doc, off, false);
        }
        let pos = ctx
            .input(|i| i.pointer.latest_pos())
            .unwrap_or_else(|| ctx.content_rect().center());
        self.cui_open(PopupKind::Context, pos);
    }

    /// One command of a customised list as a menu entry; true if clicked.
    fn cui_item(&mut self, ui: &mut Ui, reg: &AppRegistry, id: &str) -> Option<usize> {
        let i = reg.index_of(id)?;
        let c = &reg.commands()[i];
        if !c.is_visible(self) {
            return None;
        }
        self.command_item(ui, reg, i).then_some(i)
    }

    /// The entries of `items` (separators collapsed); the clicked command.
    fn cui_list(&mut self, ui: &mut Ui, reg: &AppRegistry, items: &[String]) -> Option<usize> {
        let mut run = None;
        let mut sep = false;
        let mut any = false;
        for it in items {
            if it == SEPARATOR {
                sep = any;
                continue;
            }
            if reg
                .index_of(it)
                .is_none_or(|i| !reg.commands()[i].is_visible(self))
            {
                continue;
            }
            if std::mem::take(&mut sep) {
                ui.separator();
            }
            any = true;
            if let Some(i) = self.cui_item(ui, reg, it) {
                run = Some(i);
            }
        }
        run
    }

    /// The user menus after the standard menus of the menu bar; returns
    /// where the last one ends (the title bar's free area starts there).
    pub(super) fn cui_user_menus(
        &mut self,
        ui: &mut Ui,
        reg: &AppRegistry,
        run: &mut Option<usize>,
    ) -> f32 {
        let mut end = f32::NEG_INFINITY;
        let menus = self.settings.ui.user_menus.clone();
        for m in menus.iter().filter(|m| !m.items.is_empty()) {
            let title = if m.name.is_empty() {
                tr("Usuario")
            } else {
                m.name.as_str()
            };
            let r = ui.menu_button(title, |ui| {
                if let Some(i) = menu_scroll(ui, |ui| self.cui_list(ui, reg, &m.items)) {
                    *run = Some(i);
                    ui.close();
                }
            });
            end = end.max(r.response.rect.right());
        }
        end
    }

    /// Draws the open popup menu; runs the chosen command.
    pub(super) fn cui_popups(&mut self, ctx: &Context) {
        let Some(mut p) = self.cui.popup.take() else {
            return;
        };
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.focus_editor = true;
            return;
        }
        let reg = self.cmds.reg.clone();
        let mut run = None;
        let r = egui::Area::new(egui::Id::unique((
            "myedit-popup",
            p.kind == PopupKind::User,
        )))
        .order(egui::Order::Foreground)
        .fixed_pos(p.pos)
        .constrain(true)
        .show(ctx, |ui| {
            egui::Frame::menu(ui.style()).show(ui, |ui| {
                ui.set_min_width(200.0);
                match p.kind {
                    PopupKind::Context => {
                        let items = self.settings.ui.context_menu.clone();
                        if items.is_empty() {
                            ui.label(RichText::new(tr("(menú vacío)")).weak());
                        }
                        run = menu_scroll(ui, |ui| self.cui_list(ui, &reg, &items));
                    }
                    PopupKind::User => {
                        let menus: Vec<CommandList> = self
                            .settings
                            .ui
                            .user_menus
                            .iter()
                            .filter(|m| !m.items.is_empty())
                            .cloned()
                            .collect();
                        if menus.len() == 1 {
                            run = menu_scroll(ui, |ui| self.cui_list(ui, &reg, &menus[0].items));
                        } else {
                            for m in &menus {
                                let title = if m.name.is_empty() {
                                    tr("Usuario")
                                } else {
                                    m.name.as_str()
                                };
                                ui.menu_button(title, |ui| {
                                    if let Some(i) =
                                        menu_scroll(ui, |ui| self.cui_list(ui, &reg, &m.items))
                                    {
                                        run = Some(i);
                                    }
                                });
                            }
                        }
                    }
                }
            });
        });
        p.age += 1;
        let clicked_out = p.age > 1
            && ctx.input(|i| i.pointer.any_pressed())
            && ctx
                .input(|i| i.pointer.interact_pos())
                .is_some_and(|pos| !r.response.rect.contains(pos))
            // Submenus are popups of their own (foreground layers).
            && ctx
                .input(|i| i.pointer.interact_pos())
                .and_then(|pos| ctx.layer_id_at(pos))
                .is_none_or(|l| matches!(l.order, egui::Order::Background | egui::Order::Middle));
        if let Some(i) = run {
            self.focus_editor = true;
            let _ = self.run_index(ctx, i, Source::Menu);
        } else if !clicked_out {
            self.cui.popup = Some(p);
        }
    }

    // ------------------------------------------------------------------
    // Toolbars and the function bar
    // ------------------------------------------------------------------

    fn cui_bar(&mut self, ui: &mut Ui, items: &[String], record: bool) -> Option<usize> {
        let reg = self.cmds.reg.clone();
        let mut run = None;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let mut sep = false;
            let mut any = false;
            for it in items {
                if it == SEPARATOR {
                    sep = any;
                    continue;
                }
                let Some(i) = reg.index_of(it) else { continue };
                let c = &reg.commands()[i];
                if !c.is_visible(self) {
                    continue;
                }
                if std::mem::take(&mut sep) {
                    ui.separator();
                }
                any = true;
                if record {
                    self.cui.drawn.push(c.id);
                }
                let state = c.is_enabled(self);
                let label = short_label(c.id, c.name);
                let mut b = Button::new(label).small();
                if let Some(f) = c.checked {
                    b = b.selected(f(self));
                }
                let keys = self.cmds.shortcut_label(i);
                let tip = if keys.is_empty() {
                    tr(c.name).to_string()
                } else {
                    format!("{} ({keys})", tr(c.name))
                };
                let resp = ui.add_enabled(state.is_ok(), b).on_hover_text(tip);
                let resp = match state {
                    Err(r) if !r.is_empty() => resp.on_disabled_hover_text(tr(r)),
                    _ => resp,
                };
                if resp.clicked() {
                    run = Some(i);
                }
            }
        });
        run
    }

    /// The main toolbar and the shown custom toolbars (top panels).
    pub(super) fn cui_toolbars(&mut self, ui: &mut Ui) {
        self.cui.drawn.clear();
        let mut run = None;
        if self.settings.ui.toolbar && !self.settings.ui.toolbar_items.is_empty() {
            let items = self.settings.ui.toolbar_items.clone();
            egui::Panel::top("toolbar").show(ui, |ui| {
                run = run.or(self.cui_bar(ui, &items, true));
            });
        }
        let bars: Vec<(usize, Vec<String>)> = self
            .settings
            .ui
            .custom_bars
            .iter()
            .enumerate()
            .filter(|(_, b)| b.shown && !b.items.is_empty())
            .map(|(i, b)| (i, b.items.clone()))
            .collect();
        for (n, items) in bars {
            egui::Panel::top(egui::Id::unique(("custom-bar", n))).show(ui, |ui| {
                run = run.or(self.cui_bar(ui, &items, false));
            });
        }
        if let Some(i) = run {
            let ctx = ui.ctx().clone();
            let _ = self.run_index(&ctx, i, Source::Menu);
        }
    }

    /// The function bar: F1-F12 with the commands of the modifiers held.
    pub(super) fn cui_function_bar(&mut self, ui: &mut Ui) {
        if !self.settings.ui.function_bar {
            return;
        }
        let m = ui.ctx().input(|i| i.modifiers);
        let reg = self.cmds.reg.clone();
        let mut run = None;
        egui::Panel::bottom("function-bar").show(ui, |ui| {
            ui.columns(12, |cols| {
                for (n, col) in cols.iter_mut().enumerate() {
                    let key = Key::ALL
                        .iter()
                        .copied()
                        .find(|k| k.name() == format!("F{}", n + 1))
                        .unwrap_or(Key::F1);
                    let ch = Chord::new(m.command || m.ctrl, m.alt, m.shift, key);
                    let owner = self
                        .cmds
                        .keymap
                        .lookup(ch)
                        .filter(|&i| reg.commands()[i].is_visible(self));
                    let name = owner.map_or(String::new(), |i| {
                        short_label(reg.commands()[i].id, reg.commands()[i].name)
                    });
                    let enabled = owner.is_some_and(|i| reg.commands()[i].is_enabled(self).is_ok());
                    let b = Button::new(RichText::new(format!("F{} {name}", n + 1)).small())
                        .truncate()
                        .min_size(egui::vec2(col.available_width(), 0.0));
                    let resp = col.add_enabled(enabled, b);
                    let resp = match owner {
                        Some(i) => resp.on_hover_text(tr(reg.commands()[i].name)),
                        None => resp,
                    };
                    if resp.clicked() {
                        run = owner;
                    }
                }
            });
        });
        if let Some(i) = run {
            let ctx = ui.ctx().clone();
            let _ = self.run_index(&ctx, i, Source::Menu);
        }
    }

    // ------------------------------------------------------------------
    // "Personalizar barras y menús…"
    // ------------------------------------------------------------------

    pub(super) fn cui_dialogs(&mut self, ctx: &Context) {
        let Some(mut d) = self.cui.dialog.take() else {
            return;
        };
        let reg = self.cmds.reg.clone();
        let mut open = true;
        let mut done: Option<bool> = None;
        egui::Window::new(tr("Personalizar barras y menús"))
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size([720.0, 480.0])
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    for (t, name) in [
                        (Tab::Toolbar, "Barra de herramientas"),
                        (Tab::Bars, "Barras personalizadas"),
                        (Tab::Context, "Menú contextual"),
                        (Tab::UserMenus, "Menús de usuario"),
                        (Tab::Hidden, "Ocultar en los menús"),
                    ] {
                        ui.selectable_value(&mut d.tab, t, tr(name));
                    }
                });
                ui.separator();
                let Customize {
                    work,
                    tab,
                    filter,
                    bar,
                    menu,
                } = &mut *d;
                match tab {
                    Tab::Toolbar => {
                        ui.checkbox(&mut work.toolbar, tr("Mostrar la barra de herramientas"));
                        list_editor(ui, &reg, &mut work.toolbar_items, filter, true, "tb");
                        if ui.button(tr("Restablecer la barra")).clicked() {
                            work.toolbar_items = uicfg::default_toolbar();
                        }
                    }
                    Tab::Bars => named_lists(ui, &reg, &mut work.custom_bars, bar, filter, true),
                    Tab::Context => {
                        list_editor(ui, &reg, &mut work.context_menu, filter, true, "ctx");
                        if ui.button(tr("Restablecer el menú")).clicked() {
                            work.context_menu = uicfg::default_context_menu();
                        }
                    }
                    Tab::UserMenus => {
                        ui.label(
                            RichText::new(tr(
                                "Cada menú de usuario aparece en la barra de menús y en «Menú de usuario» (Ctrl+K, M).",
                            ))
                            .small()
                            .weak(),
                        );
                        named_lists(ui, &reg, &mut work.user_menus, menu, filter, false)
                    }
                    Tab::Hidden => {
                        ui.label(
                            RichText::new(tr(
                                "Estos comandos no aparecen en los menús; siguen en la paleta y con su atajo.",
                            ))
                            .small()
                            .weak(),
                        );
                        list_editor(ui, &reg, &mut work.hidden_menu_items, filter, false, "hid");
                    }
                }
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button(tr("Aceptar")).clicked() {
                        done = Some(true);
                    }
                    if ui.button(tr("Cancelar")).clicked() {
                        done = Some(false);
                    }
                });
            });
        match done {
            Some(true) => {
                self.cui_apply(ctx, d.work);
            }
            Some(false) => {}
            None if open => self.cui.dialog = Some(d),
            None => {}
        }
    }

    /// Keeps the edited lists (the dialog's "Aceptar").
    pub(super) fn cui_apply(&mut self, ctx: &Context, work: UiSettings) {
        self.settings.ui = work;
        self.mark_settings(ctx.input(|i| i.time));
        self.set_message(tr("Barras y menús personalizados guardados"));
    }
}

/// A list of command ids with up / down / remove, plus a filtered list of
/// commands to add (and a separator when `seps`).
fn list_editor(
    ui: &mut Ui,
    reg: &AppRegistry,
    list: &mut Vec<String>,
    filter: &mut String,
    seps: bool,
    salt: &str,
) {
    ui.columns(2, |cols| {
        cols[0].label(RichText::new(tr("Elementos")).strong());
        let mut act: Option<(usize, isize)> = None;
        egui::ScrollArea::vertical()
            .id_salt(("cui-items", salt))
            .max_height(300.0)
            .show(&mut cols[0], |ui| {
                for (i, it) in list.iter().enumerate() {
                    ui.horizontal(|ui| {
                        if ui.small_button(tr("Subir")).clicked() {
                            act = Some((i, -1));
                        }
                        if ui.small_button(tr("Bajar")).clicked() {
                            act = Some((i, 1));
                        }
                        if ui.small_button(tr("Quitar")).clicked() {
                            act = Some((i, 0));
                        }
                        let text = if it == SEPARATOR {
                            tr("— separador —").to_string()
                        } else {
                            match reg.get(it) {
                                Some(c) => tr(c.name).to_string(),
                                None => format!("{it} ({})", tr("no disponible")),
                            }
                        };
                        ui.label(text);
                    });
                }
            });
        match act {
            Some((i, 0)) => {
                list.remove(i);
            }
            Some((i, d)) => {
                uicfg::move_item(list, i, d);
            }
            None => {}
        }
        let ui = &mut cols[1];
        ui.label(RichText::new(tr("Añadir un comando")).strong());
        ui.add(
            TextEdit::singleline(filter)
                .hint_text(tr("nombre o id"))
                .desired_width(f32::INFINITY),
        );
        if seps && ui.button(tr("Añadir separador")).clicked() {
            list.push(SEPARATOR.to_string());
        }
        egui::ScrollArea::vertical()
            .id_salt(("cui-add", salt))
            .max_height(260.0)
            .show(ui, |ui| {
                for c in matching(reg, filter).into_iter().take(60) {
                    if ui
                        .selectable_label(false, tr(c.name))
                        .on_hover_text(c.id)
                        .clicked()
                        && (seps || !list.iter().any(|x| x == c.id))
                    {
                        list.push(c.id.to_string());
                    }
                }
            });
    });
}

/// Registry commands whose name or id contains `filter` (case-insensitive;
/// both languages), palette order.
fn matching<'a>(reg: &'a AppRegistry, filter: &str) -> Vec<&'a Command<MyEditApp>> {
    let f = filter.trim().to_lowercase();
    reg.commands()
        .iter()
        .filter(|c| c.in_palette)
        .filter(|c| {
            f.is_empty()
                || c.name.to_lowercase().contains(&f)
                || tr(c.name).to_lowercase().contains(&f)
                || c.id.contains(&f)
        })
        .collect()
}

/// Named lists (custom bars or user menus): pick one, rename, show, delete,
/// new; then edit its items.
fn named_lists(
    ui: &mut Ui,
    reg: &AppRegistry,
    lists: &mut Vec<CommandList>,
    sel: &mut usize,
    filter: &mut String,
    bars: bool,
) {
    ui.horizontal(|ui| {
        for (i, l) in lists.iter().enumerate() {
            let name = if l.name.is_empty() {
                tr("(sin nombre)")
            } else {
                l.name.as_str()
            };
            ui.selectable_value(sel, i, name);
        }
        if lists.len() < MAX_BARS && ui.button(tr("Nueva")).clicked() {
            let n = lists.len() + 1;
            lists.push(CommandList {
                name: format!("{} {n}", tr(if bars { "Barra" } else { "Menú" })),
                shown: true,
                items: Vec::new(),
            });
            *sel = lists.len() - 1;
        }
    });
    if lists.is_empty() {
        ui.label(RichText::new(tr("No hay ninguna; pulsa «Nueva».")).weak());
        return;
    }
    *sel = (*sel).min(lists.len() - 1);
    let mut delete = false;
    ui.horizontal(|ui| {
        ui.label(tr("Nombre:"));
        ui.add(TextEdit::singleline(&mut lists[*sel].name).desired_width(200.0));
        if bars {
            ui.checkbox(&mut lists[*sel].shown, tr("Mostrar"));
        }
        if ui.button(tr("Eliminar")).clicked() {
            delete = true;
        }
    });
    if delete {
        lists.remove(*sel);
        *sel = sel.saturating_sub(1);
        return;
    }
    let salt = if bars { "bar" } else { "menu" };
    list_editor(ui, reg, &mut lists[*sel].items, filter, true, salt);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_lists_name_registered_commands() {
        let r = super::super::app_commands::build_registry();
        for id in uicfg::default_toolbar()
            .iter()
            .chain(uicfg::default_context_menu().iter())
            .filter(|i| *i != SEPARATOR)
        {
            assert!(r.get(id).is_some(), "{id}");
        }
        assert!(short_label("file.new", "Nuevo") == "Nuevo");
        let long = short_label("x.y", "Un nombre de comando larguísimo…");
        assert!(long.chars().count() <= 18 && long.ends_with('…'), "{long}");
        assert_eq!(matching(&r, "file.save_as").len(), 1);
    }
}
