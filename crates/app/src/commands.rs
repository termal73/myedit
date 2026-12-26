//! Command registry: every user-visible action of the editor (menu items,
//! keyboard shortcuts, command palette) is a [`Command`] registered once,
//! with a stable id (`"edit.undo"`), a Spanish display name, a category, its
//! default shortcuts, an optional enabled predicate and a run function.
//!
//! Menus, shortcuts and the palette all dispatch through the registry, so a
//! feature only has to register its commands to show up everywhere and be
//! rebindable from `keybindings.json` / "Atajos de teclado".
//!
//! The registry is generic over the application type `A` (in the app it is
//! `MyEditApp`), which keeps it testable without a window.
//!
//! # Adding a command (other modules / branches)
//!
//! ```ignore
//! pub(super) fn register(r: &mut Registry<MyEditApp>) {
//!     r.add(
//!         Command::new("edit.duplicate_line", "Duplicar línea", Menu::Editar, |app, _ctx| {
//!             app.duplicate_line()
//!         })
//!         .keys(&["Ctrl+D"])
//!         .scope(Scope::Editor)
//!         .enabled(|app| app.can_edit())
//!         .menu(30),
//!     );
//! }
//! ```
//!
//! `menu(group)` places the command in its category's menu; items are sorted
//! by group (then registration order) and a separator is drawn wherever the
//! group changes. `submenu("Mayúsculas y minúsculas")` nests it, and
//! `in_menu(Menu::Convertir, group)` puts it in a menu other than its
//! category. Commands without `menu(..)` are only reachable from the palette
//! and their shortcuts.

use std::collections::HashMap;
use std::fmt;

use eframe::egui::{Context, Key, Modifiers, Ui};

// ----------------------------------------------------------------------
// Key chords
// ----------------------------------------------------------------------

/// A key plus modifiers, e.g. `Ctrl+Shift+P`. `ctrl` is egui's "command"
/// modifier (Ctrl on Windows and Linux).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Chord {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub key: Key,
}

/// Keys that are only modifiers: never the "key" of a chord.
pub fn is_modifier_key(k: Key) -> bool {
    matches!(
        k,
        Key::ShiftLeft
            | Key::ShiftRight
            | Key::ControlLeft
            | Key::ControlRight
            | Key::AltLeft
            | Key::AltRight
            | Key::SuperLeft
            | Key::SuperRight
            | Key::CapsLock
            | Key::NumLock
            | Key::ScrollLock
            | Key::Fn
    )
}

/// Punctuation keys whose logical key often needs Shift on some layouts
/// (`+` is Shift+`=` on a US keyboard but a key of its own on a Spanish
/// one): a chord with Shift that matches nothing is retried without it.
pub fn is_symbol_key(k: Key) -> bool {
    matches!(
        k,
        Key::Plus
            | Key::Equals
            | Key::Minus
            | Key::Colon
            | Key::Comma
            | Key::Period
            | Key::Semicolon
            | Key::Backslash
            | Key::Slash
            | Key::Pipe
            | Key::Questionmark
            | Key::Exclamationmark
            | Key::OpenBracket
            | Key::CloseBracket
            | Key::OpenCurlyBracket
            | Key::CloseCurlyBracket
            | Key::Backtick
            | Key::Quote
    )
}

/// Key names accepted besides egui's own (case-insensitive).
fn key_alias(name: &str) -> Option<Key> {
    Some(match name.to_ascii_lowercase().as_str() {
        "supr" | "del" | "suprimir" => Key::Delete,
        "ins" => Key::Insert,
        "inicio" => Key::Home,
        "fin" => Key::End,
        "intro" | "entrar" => Key::Enter,
        "espacio" => Key::Space,
        "repág" | "repag" | "pgup" => Key::PageUp,
        "avpág" | "avpag" | "pgdn" | "pgdown" => Key::PageDown,
        "tabulador" => Key::Tab,
        "retroceso" => Key::Backspace,
        "arriba" => Key::ArrowUp,
        "abajo" => Key::ArrowDown,
        "izquierda" => Key::ArrowLeft,
        "derecha" => Key::ArrowRight,
        _ => return None,
    })
}

fn parse_key(name: &str) -> Option<Key> {
    Key::from_name(name)
        .or_else(|| {
            Key::ALL
                .iter()
                .copied()
                .find(|k| k.name().eq_ignore_ascii_case(name))
        })
        .or_else(|| key_alias(name))
        .filter(|k| !is_modifier_key(*k))
}

impl Chord {
    pub const fn new(ctrl: bool, alt: bool, shift: bool, key: Key) -> Chord {
        Chord {
            ctrl,
            alt,
            shift,
            key,
        }
    }

    /// The chord of a key event.
    pub fn from_event(key: Key, m: Modifiers) -> Chord {
        Chord {
            ctrl: m.command || m.ctrl,
            alt: m.alt,
            shift: m.shift,
            key,
        }
    }

    pub fn without_shift(self) -> Chord {
        Chord {
            shift: false,
            ..self
        }
    }

    /// Parses `"Ctrl+Shift+P"`, `"shift+f3"`, `"Ctrl++"`, `"Ctrl+="`,
    /// `"Alt+Enter"`... Modifiers are case-insensitive (`Ctrl`/`Control`/
    /// `Cmd`, `Shift`/`Mayús`, `Alt`/`Option`), in any order.
    pub fn parse(s: &str) -> Result<Chord, String> {
        let s = s.trim();
        if s.is_empty() {
            return Err("combinación vacía".into());
        }
        // "Ctrl++" (the key is "+") or a lone "+".
        let (mods, key) = if s == "+" {
            ("", "+")
        } else if let Some(m) = s.strip_suffix("++") {
            (m, "+")
        } else {
            match s.rfind('+') {
                Some(i) => (&s[..i], &s[i + 1..]),
                None => ("", s),
            }
        };
        let mut c = Chord::new(false, false, false, Key::A);
        for m in mods.split('+').map(str::trim).filter(|m| !m.is_empty()) {
            match m.to_lowercase().as_str() {
                "ctrl" | "control" | "ctl" | "cmd" | "command" | "ctrl/cmd" => c.ctrl = true,
                "shift" | "mayús" | "mayus" | "mayúsculas" => c.shift = true,
                "alt" | "option" | "opt" => c.alt = true,
                _ => return Err(format!("modificador desconocido «{m}»")),
            }
        }
        let key = key.trim();
        c.key = parse_key(key).ok_or_else(|| {
            if key.is_empty() {
                "falta la tecla".to_string()
            } else {
                format!("tecla desconocida «{key}»")
            }
        })?;
        Ok(c)
    }

    fn mods_prefix(&self) -> String {
        let mut s = String::new();
        if self.ctrl {
            s += "Ctrl+";
        }
        if self.alt {
            s += "Alt+";
        }
        if self.shift {
            s += "Shift+";
        }
        s
    }

    /// For menus and the palette: `Ctrl++`, `Shift+F3`, `Ctrl+⏶`.
    pub fn label(&self) -> String {
        let key = match self.key {
            Key::Minus => "-",
            k => k.symbol_or_name(),
        };
        format!("{}{key}", self.mods_prefix())
    }
}

/// A two-stroke shortcut (`Ctrl+K, Ctrl+C`): the first chord (the
/// prefix) is pressed, then the second.
pub type Seq = [Chord; 2];

/// Parses `"Ctrl+K, Ctrl+C"` (also `"Ctrl+K Ctrl+C"`) into a sequence;
/// `Ok(None)` when the text is a single chord.
pub fn parse_seq(s: &str) -> Result<Option<Seq>, String> {
    let s = s.trim();
    let split = s.find(',').or_else(|| {
        // "Ctrl+K Ctrl+C": a space between two chords (not "Ctrl + K").
        let i = s.find(' ')?;
        let (a, b) = (s[..i].trim_end(), s[i..].trim_start());
        (!a.ends_with('+') && !b.starts_with('+') && Chord::parse(a).is_ok()).then_some(i)
    });
    match split {
        // A "," right after "+" is the comma key ("Ctrl+,").
        Some(i) if !s[..i].trim_end().ends_with('+') && !s[..i].trim().is_empty() => {
            let (a, b) = (s[..i].trim(), s[i + 1..].trim());
            if b.is_empty() {
                return Err("falta la segunda tecla".into());
            }
            Ok(Some([Chord::parse(a)?, Chord::parse(b)?]))
        }
        _ => Chord::parse(s).map(|_| None),
    }
}

/// `Ctrl+K, Ctrl+C` (menus, palette, keybindings.json).
pub fn seq_label(q: &Seq) -> String {
    format!("{}, {}", q[0].label(), q[1].label())
}

/// Canonical form of a sequence written to `keybindings.json`.
pub fn seq_string(q: &Seq) -> String {
    format!("{}, {}", q[0], q[1])
}

/// Canonical form written to `keybindings.json`: `Ctrl+Shift+P`, `Ctrl+Plus`.
impl fmt::Display for Chord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.mods_prefix(), self.key.name())
    }
}

// ----------------------------------------------------------------------
// Commands
// ----------------------------------------------------------------------

/// The top-level menus, in menu bar order. Also the category of a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Menu {
    Archivo,
    Editar,
    Buscar,
    Ver,
    Convertir,
    Csv,
    Herramientas,
    Macros,
    Ventana,
    Ayuda,
}

impl Menu {
    pub const ALL: [Menu; 10] = [
        Menu::Archivo,
        Menu::Editar,
        Menu::Buscar,
        Menu::Ver,
        Menu::Convertir,
        Menu::Csv,
        Menu::Herramientas,
        Menu::Macros,
        Menu::Ventana,
        Menu::Ayuda,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Menu::Archivo => "Archivo",
            Menu::Editar => "Editar",
            Menu::Buscar => "Buscar",
            Menu::Ver => "Ver",
            Menu::Convertir => "Convertir",
            Menu::Csv => "CSV",
            Menu::Herramientas => "Herramientas",
            Menu::Macros => "Macros",
            Menu::Ventana => "Ventana",
            Menu::Ayuda => "Ayuda",
        }
    }
}

/// Where a command's shortcuts work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Scope {
    /// Anywhere in the window (also while typing in the find bar).
    #[default]
    Global,
    /// Only while the text editor has the keyboard focus, so text boxes
    /// keep their own Ctrl+A / Ctrl+Z / Esc...
    Editor,
}

pub type RunFn<A> = fn(&mut A, &Context);
/// Run function of a command generated from a table (multi-selection,
/// transforms, grep...): it gets the command's table index back.
pub type RunArgFn<A> = fn(&mut A, &Context, usize);
/// `Err(reason)` disables the command; the reason (may be empty) is shown
/// as a tooltip in menus and in the palette.
pub type EnabledFn<A> = fn(&A) -> Result<(), &'static str>;
pub type CheckedFn<A> = fn(&A) -> bool;
/// Free-form menu content (recent files list, open tabs...).
pub type WidgetFn<A> = fn(&mut A, &mut Ui);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MenuPlace {
    pub menu: Menu,
    pub submenu: Option<&'static str>,
    pub group: u16,
}

pub struct Command<A> {
    pub id: &'static str,
    pub name: &'static str,
    pub category: Menu,
    /// Default shortcuts (the user can override them).
    pub keys: Vec<Chord>,
    /// Default two-stroke shortcuts (`Ctrl+K, Ctrl+C`).
    pub seqs: Vec<Seq>,
    /// Shortcut text handled outside the app (e.g. "Alt+F4"), display only.
    pub hint: Option<&'static str>,
    pub scope: Scope,
    pub enabled: Option<EnabledFn<A>>,
    /// Shown as a checkbox (or a radio button with `radio`).
    pub checked: Option<CheckedFn<A>>,
    pub radio: bool,
    pub tooltip: Option<&'static str>,
    pub in_palette: bool,
    /// Hidden from menus, the palette and shortcuts while it returns
    /// false (e.g. AI commands without an AI connection).
    pub visible: Option<CheckedFn<A>>,
    pub menu: Option<MenuPlace>,
    run: RunFn<A>,
    /// Table-driven run function and its argument (overrides `run`).
    run_arg: Option<(RunArgFn<A>, usize)>,
}

impl<A> Command<A> {
    pub fn new(id: &'static str, name: &'static str, category: Menu, run: RunFn<A>) -> Self {
        Command {
            id,
            name,
            category,
            keys: Vec::new(),
            seqs: Vec::new(),
            hint: None,
            scope: Scope::Global,
            enabled: None,
            checked: None,
            radio: false,
            tooltip: None,
            in_palette: true,
            visible: None,
            menu: None,
            run,
            run_arg: None,
        }
    }

    /// A command whose run function receives `arg` (an index into the
    /// table the command was generated from).
    pub fn with_arg(
        id: &'static str,
        name: &'static str,
        category: Menu,
        run: RunArgFn<A>,
        arg: usize,
    ) -> Self {
        let mut c = Command::new(id, name, category, |_, _| {});
        c.run_arg = Some((run, arg));
        c
    }

    /// Runs the command (no enabled check: see `is_enabled`).
    pub fn call(&self, app: &mut A, ctx: &Context) {
        match self.run_arg {
            Some((f, arg)) => f(app, ctx, arg),
            None => (self.run)(app, ctx),
        }
    }

    /// Default shortcuts. Panics on an invalid chord (a programming error,
    /// caught by the registry tests).
    pub fn keys(mut self, keys: &[&str]) -> Self {
        self.keys = keys
            .iter()
            .map(|k| Chord::parse(k).unwrap_or_else(|e| panic!("{}: atajo «{k}»: {e}", self.id)))
            .collect();
        self
    }

    /// Default two-stroke shortcuts (`"Ctrl+K, Ctrl+C"`). Panics on an
    /// invalid one (caught by the registry tests).
    pub fn seqs(mut self, seqs: &[&str]) -> Self {
        self.seqs = seqs
            .iter()
            .map(|k| match parse_seq(k) {
                Ok(Some(q)) => q,
                Ok(None) => panic!("{}: atajo «{k}»: no es de dos pulsaciones", self.id),
                Err(e) => panic!("{}: atajo «{k}»: {e}", self.id),
            })
            .collect();
        self
    }

    /// Default shortcuts given as chords (generated command tables).
    pub fn chords(mut self, keys: &[Chord]) -> Self {
        self.keys = keys.to_vec();
        self
    }

    pub fn hint(mut self, hint: &'static str) -> Self {
        self.hint = Some(hint);
        self
    }

    pub fn scope(mut self, scope: Scope) -> Self {
        self.scope = scope;
        self
    }

    pub fn enabled(mut self, f: EnabledFn<A>) -> Self {
        self.enabled = Some(f);
        self
    }

    pub fn checked(mut self, f: CheckedFn<A>) -> Self {
        self.checked = Some(f);
        self
    }

    pub fn radio(mut self, f: CheckedFn<A>) -> Self {
        self.checked = Some(f);
        self.radio = true;
        self
    }

    pub fn tooltip(mut self, t: &'static str) -> Self {
        self.tooltip = Some(t);
        self
    }

    /// Not listed in the command palette.
    #[allow(dead_code)] // extension API
    pub fn hidden(mut self) -> Self {
        self.in_palette = false;
        self
    }

    /// Only shown (menus, palette) and reachable by shortcut while `f`
    /// returns true.
    pub fn visible(mut self, f: CheckedFn<A>) -> Self {
        self.visible = Some(f);
        self
    }

    pub fn is_visible(&self, app: &A) -> bool {
        self.visible.is_none_or(|f| f(app))
    }

    /// Shows the command in the menu of its category.
    pub fn menu(mut self, group: u16) -> Self {
        self.menu = Some(MenuPlace {
            menu: self.category,
            submenu: None,
            group,
        });
        self
    }

    /// Shows the command in `menu` (not necessarily its category).
    #[allow(dead_code)] // extension API
    pub fn in_menu(mut self, menu: Menu, group: u16) -> Self {
        self.menu = Some(MenuPlace {
            menu,
            submenu: None,
            group,
        });
        self
    }

    /// Nests the menu entry in a submenu (call after `menu`/`in_menu`).
    pub fn submenu(mut self, name: &'static str) -> Self {
        let place = self.menu.get_or_insert(MenuPlace {
            menu: self.category,
            submenu: None,
            group: 0,
        });
        place.submenu = Some(name);
        self
    }

    pub fn is_enabled(&self, app: &A) -> Result<(), &'static str> {
        self.enabled.map_or(Ok(()), |f| f(app))
    }
}

/// One entry of a built menu.
pub enum MenuNode {
    Command(usize),
    Widget(usize),
    Separator,
    Submenu(&'static str, Vec<MenuNode>),
}

struct WidgetEntry<A> {
    place: MenuPlace,
    draw: WidgetFn<A>,
}

pub struct Registry<A> {
    cmds: Vec<Command<A>>,
    index: HashMap<&'static str, usize>,
    widgets: Vec<WidgetEntry<A>>,
}

impl<A> Default for Registry<A> {
    fn default() -> Self {
        Registry {
            cmds: Vec::new(),
            index: HashMap::new(),
            widgets: Vec::new(),
        }
    }
}

impl<A> Registry<A> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a command. Panics on a duplicate id (a programming error).
    pub fn add(&mut self, cmd: Command<A>) -> &mut Self {
        assert!(
            !self.index.contains_key(cmd.id),
            "comando duplicado: {}",
            cmd.id
        );
        self.index.insert(cmd.id, self.cmds.len());
        self.cmds.push(cmd);
        self
    }

    /// Adds free-form content to a menu (drawn by `draw` with full access
    /// to the app), ordered by `group` like the commands.
    pub fn add_widget(
        &mut self,
        menu: Menu,
        submenu: Option<&'static str>,
        group: u16,
        draw: WidgetFn<A>,
    ) -> &mut Self {
        self.widgets.push(WidgetEntry {
            place: MenuPlace {
                menu,
                submenu,
                group,
            },
            draw,
        });
        self
    }

    pub fn commands(&self) -> &[Command<A>] {
        &self.cmds
    }

    #[allow(dead_code)] // extension API
    pub fn len(&self) -> usize {
        self.cmds.len()
    }

    #[allow(dead_code)] // extension API
    pub fn is_empty(&self) -> bool {
        self.cmds.is_empty()
    }

    #[allow(dead_code)] // extension API (used by e2e scripts)
    pub fn index_of(&self, id: &str) -> Option<usize> {
        self.index.get(id).copied()
    }

    #[allow(dead_code)] // extension API
    pub fn get(&self, id: &str) -> Option<&Command<A>> {
        self.index_of(id).map(|i| &self.cmds[i])
    }

    /// Moves the menu entry of command `id` into `submenu` of the same
    /// menu (`None`: the menu's top level). False if the command is not
    /// registered or has no menu entry.
    pub fn set_submenu(&mut self, id: &str, submenu: Option<&'static str>) -> bool {
        let Some(i) = self.index_of(id) else {
            return false;
        };
        match &mut self.cmds[i].menu {
            Some(p) => {
                p.submenu = submenu;
                true
            }
            None => false,
        }
    }

    pub fn widget(&self, i: usize) -> WidgetFn<A> {
        self.widgets[i].draw
    }

    /// The entries of `menu`: sorted by group then registration order (all
    /// commands before widgets of the same group), separators between
    /// groups, submenus at the position of their first entry.
    pub fn menu_tree(&self, menu: Menu) -> Vec<MenuNode> {
        // (group, kind order, seq, place, node)
        let mut items: Vec<(u16, u8, usize, MenuPlace, bool, usize)> = Vec::new();
        for (i, c) in self.cmds.iter().enumerate() {
            if let Some(p) = c.menu.filter(|p| p.menu == menu) {
                items.push((p.group, 0, i, p, true, i));
            }
        }
        for (i, w) in self.widgets.iter().enumerate() {
            if w.place.menu == menu {
                items.push((w.place.group, 1, i, w.place, false, i));
            }
        }
        items.sort_by_key(|it| (it.0, it.1, it.2));

        // Top level: plain items and submenus (with the group of their
        // first entry); each submenu collects its entries in order.
        let mut top: Vec<(u16, MenuNode)> = Vec::new();
        let mut subs: Vec<(&'static str, Vec<(u16, MenuNode)>)> = Vec::new();
        for (group, _, _, place, is_cmd, i) in items {
            let node = if is_cmd {
                MenuNode::Command(i)
            } else {
                MenuNode::Widget(i)
            };
            match place.submenu {
                None => top.push((group, node)),
                Some(name) => match subs.iter_mut().find(|s| s.0 == name) {
                    Some(s) => s.1.push((group, node)),
                    None => {
                        subs.push((name, vec![(group, node)]));
                        top.push((group, MenuNode::Submenu(name, Vec::new())));
                    }
                },
            }
        }
        let with_separators = |nodes: Vec<(u16, MenuNode)>| {
            let mut out = Vec::new();
            let mut last = None;
            for (g, n) in nodes {
                if last.is_some_and(|l| l != g) {
                    out.push(MenuNode::Separator);
                }
                last = Some(g);
                out.push(n);
            }
            out
        };
        let top: Vec<(u16, MenuNode)> = top
            .into_iter()
            .map(|(g, n)| match n {
                MenuNode::Submenu(name, _) => {
                    let pos = subs.iter().position(|s| s.0 == name).unwrap_or(0);
                    let entries = std::mem::take(&mut subs[pos].1);
                    (g, MenuNode::Submenu(name, with_separators(entries)))
                }
                n => (g, n),
            })
            .collect();
        with_separators(top)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct App {
        n: i32,
        on: bool,
    }

    fn reg() -> Registry<App> {
        let mut r = Registry::new();
        r.add(
            Command::new("a.inc", "Incrementar", Menu::Editar, |a: &mut App, _| {
                a.n += 1
            })
            .keys(&["Ctrl+I"])
            .menu(10),
        )
        .add(
            Command::new("a.dec", "Decrementar", Menu::Editar, |a: &mut App, _| {
                a.n -= 1
            })
            .enabled(|a| if a.n > 0 { Ok(()) } else { Err("ya es cero") })
            .menu(20),
        )
        .add(
            Command::new("a.toggle", "Alternar", Menu::Ver, |a: &mut App, _| {
                a.on = !a.on
            })
            .checked(|a| a.on)
            .in_menu(Menu::Editar, 20)
            .submenu("Más"),
        )
        .add(
            Command::new("a.sub2", "Otro", Menu::Editar, |_: &mut App, _| {})
                .menu(5)
                .submenu("Más"),
        )
        .add(Command::new("a.hidden", "Oculto", Menu::Editar, |_: &mut App, _| {}).hidden());
        r.add_widget(Menu::Editar, None, 10, |_, _| {});
        r
    }

    #[test]
    fn chords_parse_and_print() {
        let c = Chord::parse("Ctrl+Shift+P").unwrap();
        assert_eq!(c, Chord::new(true, false, true, Key::P));
        assert_eq!(c.to_string(), "Ctrl+Shift+P");
        assert_eq!(
            Chord::parse(" shift + f3 ").unwrap().to_string(),
            "Shift+F3"
        );
        assert_eq!(Chord::parse("ctrl++").unwrap().key, Key::Plus);
        assert_eq!(Chord::parse("Ctrl+Plus").unwrap().key, Key::Plus);
        assert_eq!(Chord::parse("Ctrl+=").unwrap().key, Key::Equals);
        assert_eq!(Chord::parse("Ctrl+-").unwrap().key, Key::Minus);
        assert_eq!(
            Chord::parse("Control+Alt+Supr").unwrap().to_string(),
            "Ctrl+Alt+Delete"
        );
        assert_eq!(
            Chord::parse("Mayús+Intro").unwrap().to_string(),
            "Shift+Enter"
        );
        assert_eq!(Chord::parse("pageup").unwrap().key, Key::PageUp);
        assert_eq!(Chord::parse("Esc").unwrap().key, Key::Escape);
        assert_eq!(Chord::parse("Ctrl+Plus").unwrap().label(), "Ctrl++");
        assert!(Chord::parse("").is_err());
        assert!(Chord::parse("Ctrl+").is_err());
        assert!(Chord::parse("Hyper+A").is_err());
        assert!(Chord::parse("Ctrl+Banana").is_err());
        assert!(
            Chord::parse("Ctrl+ShiftLeft").is_err(),
            "modifier keys are not chords"
        );
        // Round trip of every printable chord.
        for k in Key::ALL.iter().copied().filter(|k| !is_modifier_key(*k)) {
            let c = Chord::new(true, true, true, k);
            assert_eq!(Chord::parse(&c.to_string()), Ok(c), "{k:?}");
        }
    }

    #[test]
    fn sequences_parse_and_print() {
        let q = parse_seq("Ctrl+K, Ctrl+C").unwrap().unwrap();
        assert_eq!(q[0], Chord::parse("Ctrl+K").unwrap());
        assert_eq!(q[1], Chord::parse("Ctrl+C").unwrap());
        assert_eq!(parse_seq("ctrl+k ctrl+c").unwrap(), Some(q));
        assert_eq!(parse_seq("Ctrl+K,U").unwrap().unwrap()[1].key, Key::U);
        assert_eq!(seq_string(&q), "Ctrl+K, Ctrl+C");
        assert_eq!(seq_label(&q), "Ctrl+K, Ctrl+C");
        assert_eq!(parse_seq(&seq_string(&q)).unwrap(), Some(q));
        // Single chords (also "Ctrl+,", "Ctrl++" and spaced modifiers).
        assert_eq!(parse_seq("Ctrl+Shift+P").unwrap(), None);
        assert_eq!(parse_seq("Ctrl+,").unwrap(), None);
        assert_eq!(parse_seq("Alt+Shift+,").unwrap(), None);
        assert_eq!(
            parse_seq("Ctrl+K, Ctrl+,").unwrap().unwrap()[1].key,
            Key::Comma
        );
        assert_eq!(parse_seq("Ctrl + Shift + P").unwrap(), None);
        assert_eq!(parse_seq("Ctrl++").unwrap(), None);
        assert!(parse_seq("Ctrl+K,").is_err());
        assert!(parse_seq("Ctrl+K, Ctrl+Banana").is_err());
    }

    #[test]
    #[should_panic(expected = "dos pulsaciones")]
    fn single_chords_are_not_sequences() {
        let _ = Command::new("x", "X", Menu::Editar, |_: &mut App, _| {}).seqs(&["Ctrl+K"]);
    }

    #[test]
    fn event_chords_use_the_command_modifier() {
        let c = Chord::from_event(Key::S, Modifiers::COMMAND | Modifiers::SHIFT);
        assert_eq!(c, Chord::parse("Ctrl+Shift+S").unwrap());
        assert_eq!(c.without_shift(), Chord::parse("Ctrl+S").unwrap());
    }

    #[test]
    fn registry_lookup_run_and_enabled() {
        let r = reg();
        assert_eq!(r.len(), 5);
        let mut app = App::default();
        let ctx = Context::default();
        let dec = r.get("a.dec").unwrap();
        assert_eq!(dec.is_enabled(&app), Err("ya es cero"));
        r.get("a.inc").unwrap().call(&mut app, &ctx);
        assert!(dec.is_enabled(&app).is_ok());
        dec.call(&mut app, &ctx);
        assert_eq!(app.n, 0);
        assert_eq!(r.index_of("a.toggle"), Some(2));
        assert!(r.get("nope").is_none());
        assert!(!r.get("a.hidden").unwrap().in_palette);
        assert_eq!(
            r.get("a.inc").unwrap().keys,
            vec![Chord::parse("Ctrl+I").unwrap()]
        );
    }

    #[test]
    #[should_panic(expected = "duplicado")]
    fn duplicate_ids_panic() {
        let mut r = reg();
        r.add(Command::new(
            "a.inc",
            "Otra vez",
            Menu::Editar,
            |_: &mut App, _| {},
        ));
    }

    #[test]
    #[should_panic(expected = "atajo")]
    fn invalid_default_keys_panic() {
        let _ = Command::new("x", "X", Menu::Editar, |_: &mut App, _| {}).keys(&["Ctrl+Nope"]);
    }

    #[test]
    fn menus_are_grouped_with_separators_and_submenus() {
        let r = reg();
        let t = r.menu_tree(Menu::Editar);
        let shape: Vec<String> = t
            .iter()
            .map(|n| match n {
                MenuNode::Command(i) => r.commands()[*i].id.to_string(),
                MenuNode::Widget(i) => format!("w{i}"),
                MenuNode::Separator => "-".into(),
                MenuNode::Submenu(name, items) => format!("{name}[{}]", items.len()),
            })
            .collect();
        // "Más" first appears with a.sub2 (group 5), then group 10 (a.inc +
        // widget), then group 20 (a.dec; a.toggle is inside "Más").
        assert_eq!(shape, ["Más[3]", "-", "a.inc", "w0", "-", "a.dec"]);
        if let MenuNode::Submenu(_, items) = &t[0] {
            assert!(matches!(items[1], MenuNode::Separator));
        }
        assert!(r.menu_tree(Menu::Convertir).is_empty());
        assert!(
            r.menu_tree(Menu::Ver).is_empty(),
            "a.toggle moved to Editar"
        );
    }
}
