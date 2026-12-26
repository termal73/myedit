//! Commands of 0.7.0: selection and navigation (select word /
//! line, selection modes, multi-selection edges, swap / invert, logical
//! moves, window top / bottom, back / forward and the last edit position,
//! "Ir a" with line:column and byte offsets, links and Tag Links) and line
//! editing and paste (delete to the line edges, copy / paste variants,
//! line breaks at the wrap points, accents and symbols, Base64 to and from
//! binary files, the character check).
//!
//! Child module of `app`. The editor-side work is in `selnav.rs` and
//! `lineedit.rs`; this module registers the commands and keeps the
//! navigation history, the symbol window and the character check report.

use std::fs;
use std::io::{BufWriter, Write as _};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;

use eframe::egui::{self, Context, RichText};
use myedit_core::encoding_rs::{self, EncoderResult, Encoding};
use myedit_core::transform::encode::{base64_encode_bytes, Base64Decoder};

use super::app_commands::{edit_with, AppRegistry};
use super::ws_app::PasteMode;
use super::MyEditApp;
use crate::charcheck::{self, Report};
use crate::commands::{Command, Menu, Scope};
use crate::editor::lineedit::ACCENTS;
use crate::editor::selnav::SelMode;
use crate::links::Link;

fn cmd(
    id: &'static str,
    name: &'static str,
    category: Menu,
    run: fn(&mut MyEditApp, &Context),
) -> Command<MyEditApp> {
    Command::new(id, name, category, run)
}

/// Submenus.
const SELECT_MENU: &str = "Seleccionar";
const MULTISEL_MENU: &str = "Selección múltiple";
const CURSOR_MENU: &str = "Mover el cursor";
const COPY_MENU: &str = "Copiado especial";
const PASTE_MENU: &str = "Pegado especial";
const INSERT_MENU: &str = "Insertar";
const LINES_MENU: &str = "Líneas y ajuste";
const WARN_MENU: &str = "Caracteres de aviso";

/// Largest binary file "Codificar archivo en Base64" inserts (the text is
/// a third bigger and goes into the document).
pub const MAX_BASE64_FILE: u64 = 64 << 20;

// ----------------------------------------------------------------------
// Navigation history
// ----------------------------------------------------------------------

/// A caret position in a tab, with the document version it belongs to (so
/// later edits can move it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NavPos {
    pub tab: u64,
    pub off: u64,
    pub ver: u64,
}

/// Lines the caret has to move at once to count as a jump.
pub const JUMP_LINES: u64 = 10;
/// Positions kept each way.
pub const MAX_HISTORY: usize = 100;

/// Back / forward history of caret jumps (to another tab, or at least
/// [`JUMP_LINES`] lines at once: go to line, find, bookmarks, Ctrl+End,
/// definitions...) and the last edited position.
#[derive(Default)]
pub struct NavHistory {
    back: Vec<NavPos>,
    fwd: Vec<NavPos>,
    /// Where the caret was last frame, and its line.
    last: Option<(NavPos, u64)>,
    pub last_edit: Option<NavPos>,
    /// Active tab and its document version last frame.
    seen: Option<(u64, u64)>,
}

impl NavHistory {
    /// Every frame: the caret is at `cur`, on `line`.
    pub fn observe(&mut self, cur: NavPos, line: u64) {
        if let Some((prev, pline)) = self.last {
            if prev.tab != cur.tab || pline.abs_diff(line) >= JUMP_LINES {
                self.push(prev);
                self.fwd.clear();
            }
        }
        self.last = Some((cur, line));
        // An edit of the active document since last frame.
        if self.seen.is_some_and(|(t, v)| t == cur.tab && v != cur.ver) {
            self.last_edit = Some(cur);
        }
        self.seen = Some((cur.tab, cur.ver));
    }

    fn push(&mut self, p: NavPos) {
        if self
            .back
            .last()
            .is_some_and(|b| b.tab == p.tab && b.off == p.off)
        {
            return;
        }
        self.back.push(p);
        if self.back.len() > MAX_HISTORY {
            self.back.remove(0);
        }
    }

    /// One step back from `cur`.
    pub fn back(&mut self, cur: NavPos) -> Option<NavPos> {
        let p = self.back.pop()?;
        self.fwd.push(cur);
        self.last = None;
        Some(p)
    }

    /// One step forward from `cur`.
    pub fn forward(&mut self, cur: NavPos) -> Option<NavPos> {
        let p = self.fwd.pop()?;
        self.back.push(cur);
        self.last = None;
        Some(p)
    }

    /// Forgets positions in tabs that are gone.
    pub fn retain_tabs(&mut self, alive: impl Fn(u64) -> bool) {
        self.back.retain(|p| alive(p.tab));
        self.fwd.retain(|p| alive(p.tab));
        if self.last_edit.is_some_and(|p| !alive(p.tab)) {
            self.last_edit = None;
        }
    }

    #[cfg(test)]
    pub fn can_back(&self) -> bool {
        !self.back.is_empty()
    }

    #[cfg(test)]
    pub fn can_forward(&self) -> bool {
        !self.fwd.is_empty()
    }
}

// ----------------------------------------------------------------------
// "Ir a"
// ----------------------------------------------------------------------

/// What "Ir a" was asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GotoTarget {
    /// 0-based line and optional 0-based column (characters).
    Line { line: u64, col: Option<u64> },
    /// Byte offset.
    Byte(u64),
}

/// Parses the "Ir a" box: `120`, `120:5` or `120,5` (line and column,
/// 1-based; thousands separators allowed in the line), `@4096` or
/// `@0x1000` (byte offset, from 0).
pub fn parse_goto(input: &str) -> Result<GotoTarget, &'static str> {
    let t = input.trim();
    if let Some(b) = t.strip_prefix('@') {
        let b = b.trim();
        let n = match b.strip_prefix("0x").or_else(|| b.strip_prefix("0X")) {
            Some(h) => u64::from_str_radix(h, 16).ok(),
            None => clean_number(b).parse().ok(),
        };
        return n
            .map(GotoTarget::Byte)
            .ok_or("Escribe una posición en bytes válida: @1234 o @0x4D2");
    }
    let (l, c) = match t.split_once([':', ',']) {
        Some((l, c)) => (l, Some(c)),
        None => (t, None),
    };
    let line: u64 = clean_number(l)
        .parse()
        .ok()
        .filter(|n| *n >= 1)
        .ok_or("Escribe un número de línea válido (por ejemplo 120 o 120:5)")?;
    let col = match c {
        None => None,
        Some(c) => Some(
            c.trim()
                .parse::<u64>()
                .ok()
                .filter(|n| *n >= 1)
                .ok_or("Escribe un número de columna válido (desde 1)")?
                - 1,
        ),
    };
    Ok(GotoTarget::Line {
        line: line - 1,
        col,
    })
}

/// Byte offset of character `col` (0-based) in `line`, counting every byte
/// that does not continue a UTF-8 sequence as one character (so bytes that
/// are not UTF-8 count once each); the end of `line` when it is shorter.
pub fn column_offset(line: &[u8], col: u64) -> u64 {
    let mut n = 0u64;
    for (i, b) in line.iter().enumerate() {
        if b & 0xC0 != 0x80 {
            if n == col {
                return i as u64;
            }
            n += 1;
        }
    }
    line.len() as u64
}

/// `n` without the separators people type in big numbers.
fn clean_number(n: &str) -> String {
    n.chars()
        .filter(|c| !matches!(c, '.' | ' ' | '_' | '\''))
        .collect()
}

// ----------------------------------------------------------------------
// System encoding
// ----------------------------------------------------------------------

/// The system's ANSI code page as an encoding (UTF-8 outside Windows).
pub fn system_encoding() -> &'static Encoding {
    #[cfg(windows)]
    {
        // SAFETY: GetACP takes no arguments and only reads system state.
        let cp = unsafe { windows_sys::Win32::Globalization::GetACP() };
        encoding_for_codepage(cp)
    }
    #[cfg(not(windows))]
    {
        encoding_rs::UTF_8
    }
}

/// The encoding of a Windows code page (Windows-1252 when unknown).
pub fn encoding_for_codepage(cp: u32) -> &'static Encoding {
    match cp {
        65001 => encoding_rs::UTF_8,
        932 => encoding_rs::SHIFT_JIS,
        936 => encoding_rs::GBK,
        949 => encoding_rs::EUC_KR,
        950 => encoding_rs::BIG5,
        866 => encoding_rs::IBM866,
        874 => encoding_rs::WINDOWS_874,
        cp => Encoding::for_label(format!("windows-{cp}").as_bytes())
            .unwrap_or(encoding_rs::WINDOWS_1252),
    }
}

/// `text` as it comes back after a trip through `enc`: characters it
/// cannot represent become `?`. Also returns how many did.
pub fn through_encoding(text: &str, enc: &'static Encoding) -> (String, usize) {
    if enc == encoding_rs::UTF_8 {
        return (text.to_string(), 0);
    }
    let mut encoder = enc.new_encoder();
    let mut bytes = Vec::with_capacity(text.len());
    let mut buf = [0u8; 4096];
    let mut src = text;
    let mut bad = 0;
    loop {
        let (res, read, written) =
            encoder.encode_from_utf8_without_replacement(src, &mut buf, true);
        bytes.extend_from_slice(&buf[..written]);
        src = &src[read..];
        match res {
            EncoderResult::InputEmpty => break,
            EncoderResult::OutputFull => {}
            EncoderResult::Unmappable(_) => {
                bytes.push(b'?');
                bad += 1;
            }
        }
    }
    (enc.decode(&bytes).0.into_owned(), bad)
}

// ----------------------------------------------------------------------
// State
// ----------------------------------------------------------------------

/// A running or finished character check.
pub(super) enum CheckState {
    Running {
        tab: u64,
        name: String,
        cancel: Arc<AtomicBool>,
        rx: Receiver<Report>,
    },
    Done {
        tab: u64,
        name: String,
        report: Report,
    },
}

/// The state of this module in the app.
#[derive(Default)]
pub(super) struct NavState {
    pub hist: NavHistory,
    /// "Símbolos y diacríticos" window.
    pub symbols_open: bool,
    pub check: Option<CheckState>,
    /// "Decodificar Base64 a un archivo" running: its messages.
    pub b64_job: Option<Receiver<B64Msg>>,
    /// Tab switches made through `on_tab_switch` (tests).
    #[cfg(test)]
    pub tab_switches: usize,
}

/// Messages of the background "Decodificar Base64 a un archivo".
pub(super) enum B64Msg {
    /// The bytes are written to a temp file: may it replace `path`? The
    /// open tabs are checked again right before the rename.
    Ready(PathBuf, std::sync::mpsc::Sender<bool>),
    Done(Result<String, String>),
}

/// Symbols of the "Símbolos y diacríticos" window, by group.
pub const SYMBOLS: &[(&str, &str)] = &[
    (
        "Letras con diacríticos",
        "áéíóúÁÉÍÓÚàèìòùÀÈÌÒÙâêîôûÂÊÎÔÛäëïöüÄËÏÖÜñÑçÇãõÃÕåÅæÆœŒøØßÿŸ",
    ),
    ("Puntuación", "¡¿«»“”‘’„‚…–—·•†‡§¶"),
    ("Moneda", "€£¥¢$₿₽₹"),
    ("Matemáticas", "±×÷≈≠≤≥∞√∑∏∫∂∆µ°‰½¼¾¹²³"),
    ("Flechas", "←→↑↓↔↕⇐⇒⇔↵"),
    ("Otros", "©®™✓✗★☆♠♣♥♦♪"),
];

/// Accents of the dead-key commands: id, name, menu name, default key.
const ACCENT_CMDS: [(&str, &str, Option<&str>); 8] = [
    (
        "insert.accent_acute",
        "Acento agudo (´) en la siguiente letra",
        Some("Ctrl+Quote"),
    ),
    (
        "insert.accent_grave",
        "Acento grave (`) en la siguiente letra",
        Some("Ctrl+Backtick"),
    ),
    (
        "insert.accent_circumflex",
        "Circunflejo (^) en la siguiente letra",
        None,
    ),
    (
        "insert.accent_diaeresis",
        "Diéresis (¨) en la siguiente letra",
        None,
    ),
    (
        "insert.accent_tilde",
        "Tilde (~) en la siguiente letra",
        None,
    ),
    (
        "insert.accent_cedilla",
        "Cedilla (¸) en la siguiente letra",
        None,
    ),
    (
        "insert.accent_ring",
        "Anillo (˚) en la siguiente letra",
        None,
    ),
    (
        "insert.accent_caron",
        "Carón (ˇ) en la siguiente letra",
        None,
    ),
];

// ----------------------------------------------------------------------
// Registration
// ----------------------------------------------------------------------

fn editable(a: &MyEditApp) -> Result<(), &'static str> {
    let t = &a.tabs[a.active];
    let replacing = a.replace_job.as_ref().is_some_and(|j| j.tab == t.id);
    match t.lock_reason(replacing) {
        Some(r) => Err(r),
        None => Ok(()),
    }
}

/// Runs `f` on the active editor and shows its message, if any.
fn with_ed(
    a: &mut MyEditApp,
    f: impl FnOnce(&mut crate::editor::Editor, &mut myedit_core::Document) -> Option<String>,
) {
    let t = &mut a.tabs[a.active];
    if let Some(m) = f(&mut t.ed, &mut t.doc) {
        a.set_message(m);
    }
}

pub(super) fn register(r: &mut AppRegistry) {
    register_selection(r);
    register_navigation(r);
    register_line_editing(r);
}

fn register_selection(r: &mut AppRegistry) {
    let m = Menu::Editar;
    let ed = Scope::Editor;
    r.add(
        cmd("edit.select_word", "Seleccionar palabra", m, |a, _| {
            with_ed(a, |e, d| {
                e.select_word(d);
                None
            })
        })
        .scope(ed)
        .menu(30)
        .submenu(SELECT_MENU),
    );
    r.add(
        cmd("edit.select_line", "Seleccionar línea", m, |a, _| {
            with_ed(a, |e, d| {
                e.select_line(d);
                None
            })
        })
        .keys(&["Ctrl+L"])
        .scope(ed)
        .tooltip("Repetido, añade la línea siguiente")
        .menu(30)
        .submenu(SELECT_MENU),
    );
    r.add(
        cmd("edit.selection_mode", "Modo de selección", m, |a, _| {
            with_ed(a, |e, _| Some(e.toggle_sel_mode(SelMode::Stream)))
        })
        .keys(&["Ctrl+F8"])
        .scope(ed)
        .checked(|a| a.tabs[a.active].ed.sel_mode() == Some(SelMode::Stream))
        .tooltip("Las teclas del cursor amplían la selección hasta pulsar Esc")
        .menu(31)
        .submenu(SELECT_MENU),
    );
    r.add(
        cmd(
            "edit.box_selection_mode",
            "Modo de selección en columna",
            m,
            |a, _| with_ed(a, |e, _| Some(e.toggle_sel_mode(SelMode::Box))),
        )
        .keys(&["Ctrl+Shift+F8"])
        .scope(ed)
        .checked(|a| a.tabs[a.active].ed.sel_mode() == Some(SelMode::Box))
        .menu(31)
        .submenu(SELECT_MENU),
    );
    r.add(
        cmd(
            "edit.swap_selection_ends",
            "Intercambiar los extremos de la selección",
            m,
            |a, _| with_ed(a, |e, d| e.swap_selection_ends(d).err().map(String::from)),
        )
        .scope(ed)
        .menu(32)
        .submenu(SELECT_MENU),
    );
    r.add(
        cmd(
            "edit.invert_selection",
            "Invertir la selección",
            m,
            |a, _| with_ed(a, |e, d| e.invert_selection(d).err().map(String::from)),
        )
        .scope(ed)
        .menu(32)
        .submenu(SELECT_MENU),
    );
    // Multi-selection additions (submenu of feature_commands.rs).
    r.add(
        cmd(
            "edit.deselect_first",
            "Quitar la primera selección",
            m,
            |a, _| {
                with_ed(a, |e, d| {
                    e.drop_edge_selection(d, false).err().map(String::from)
                })
            },
        )
        .scope(ed)
        .menu(41)
        .submenu(MULTISEL_MENU),
    );
    r.add(
        cmd(
            "edit.deselect_last",
            "Quitar la última selección",
            m,
            |a, _| {
                with_ed(a, |e, d| {
                    e.drop_edge_selection(d, true).err().map(String::from)
                })
            },
        )
        .scope(ed)
        .menu(41)
        .submenu(MULTISEL_MENU),
    );
    r.add(
        cmd(
            "edit.carets_line_starts",
            "Cursores al inicio de las líneas seleccionadas",
            m,
            |a, _| with_ed(a, |e, d| e.carets_at_line_edges(d, false)),
        )
        .scope(ed)
        .menu(41)
        .submenu(MULTISEL_MENU),
    );
    r.add(
        cmd(
            "edit.carets_line_ends",
            "Cursores al final de las líneas seleccionadas",
            m,
            |a, _| with_ed(a, |e, d| e.carets_at_line_edges(d, true)),
        )
        .keys(&["Alt+Shift+I"])
        .scope(ed)
        .menu(41)
        .submenu(MULTISEL_MENU),
    );
}

/// A cursor movement command: id, name, default key, action.
type MoveCmd = (
    &'static str,
    &'static str,
    Option<&'static str>,
    fn(&mut MyEditApp, &Context),
);

fn register_navigation(r: &mut AppRegistry) {
    let m = Menu::Editar;
    let ed = Scope::Editor;
    let moves: [MoveCmd; 6] = [
        (
            "edit.logical_home",
            "Inicio lógico de la línea",
            None,
            |a, _| {
                with_ed(a, |e, d| {
                    e.logical_home(d, false);
                    None
                })
            },
        ),
        (
            "edit.logical_end",
            "Fin lógico de la línea",
            None,
            |a, _| {
                with_ed(a, |e, d| {
                    e.logical_end(d, false);
                    None
                })
            },
        ),
        (
            "edit.logical_line_up",
            "Línea lógica anterior",
            None,
            |a, _| {
                with_ed(a, |e, d| {
                    e.logical_line(d, -1, false);
                    None
                })
            },
        ),
        (
            "edit.logical_line_down",
            "Línea lógica siguiente",
            None,
            |a, _| {
                with_ed(a, |e, d| {
                    e.logical_line(d, 1, false);
                    None
                })
            },
        ),
        (
            "edit.window_top",
            "Principio de la ventana",
            Some("Ctrl+PageUp"),
            |a, _| {
                with_ed(a, |e, d| {
                    e.window_edge(d, false, false);
                    None
                })
            },
        ),
        (
            "edit.window_bottom",
            "Final de la ventana",
            Some("Ctrl+PageDown"),
            |a, _| {
                with_ed(a, |e, d| {
                    e.window_edge(d, true, false);
                    None
                })
            },
        ),
    ];
    for (id, name, key, run) in moves {
        let mut c = cmd(id, name, m, run)
            .scope(ed)
            .menu(33)
            .submenu(CURSOR_MENU);
        if id.starts_with("edit.logical") {
            c = c.tooltip("Por líneas completas aunque el ajuste de línea las parta en filas");
        }
        if let Some(k) = key {
            c = c.keys(&[k]);
        }
        r.add(c);
    }
    let b = Menu::Buscar;
    r.add(
        cmd(
            "search.nav_back",
            "Atrás (posición anterior)",
            b,
            |a, _| a.nav_step(false),
        )
        .keys(&["Alt+Left"])
        .tooltip("Vuelve a donde estaba el cursor antes del último salto")
        .menu(31),
    );
    r.add(
        cmd(
            "search.nav_forward",
            "Adelante (posición siguiente)",
            b,
            |a, _| a.nav_step(true),
        )
        .keys(&["Alt+Right"])
        .menu(31),
    );
    r.add(
        cmd(
            "search.last_edit",
            "Ir a la última posición editada",
            b,
            |a, _| a.nav_last_edit(),
        )
        .keys(&["Ctrl+Q"])
        .menu(31),
    );
    r.add(
        cmd("edit.open_link", "Abrir el enlace del cursor", m, |a, _| {
            let t = &a.tabs[a.active];
            match crate::links::link_at(&t.doc, t.ed.caret()) {
                Some(l) => a.open_link(l),
                None => a.set_message(
                    "No hay ningún enlace ni referencia «archivo:línea» bajo el cursor",
                ),
            }
        })
        .tooltip("Direcciones web y de correo, y referencias «archivo:línea» (Tag Links). También con Ctrl+clic")
        .menu(95),
    );
}

fn register_line_editing(r: &mut AppRegistry) {
    let m = Menu::Editar;
    let ed = Scope::Editor;
    r.add(
        cmd(
            "edit.delete_to_line_end",
            "Borrar hasta el final de la línea",
            m,
            |a, _| edit_with(a, |t, out| t.ed.delete_to_line_edge(&mut t.doc, true, out)),
        )
        .keys(&["Ctrl+Shift+Delete"])
        .scope(ed)
        .enabled(editable)
        .menu(50)
        .submenu(LINES_MENU),
    );
    r.add(
        cmd(
            "edit.delete_to_line_start",
            "Borrar hasta el principio de la línea",
            m,
            |a, _| edit_with(a, |t, out| t.ed.delete_to_line_edge(&mut t.doc, false, out)),
        )
        .keys(&["Ctrl+Shift+Backspace"])
        .scope(ed)
        .enabled(editable)
        .menu(50)
        .submenu(LINES_MENU),
    );
    r.add(
        cmd(
            "edit.insert_wrap_breaks",
            "Insertar saltos de línea en los puntos de ajuste",
            m,
            |a, _| edit_with(a, |t, out| t.ed.insert_wrap_breaks(&mut t.doc, out)),
        )
        .scope(ed)
        .enabled(editable)
        .tooltip("Con el ajuste de línea activado: parte de verdad las filas de la selección (o de la línea del cursor)")
        .menu(51)
        .submenu(LINES_MENU),
    );
    r.add(
        cmd(
            "edit.remove_line_breaks",
            "Quitar los saltos de línea de la selección",
            m,
            |a, _| edit_with(a, |t, out| t.ed.remove_line_breaks(&mut t.doc, out)),
        )
        .scope(ed)
        .enabled(editable)
        .tooltip("Une las líneas seleccionadas (deshace «Insertar saltos de línea en los puntos de ajuste»)")
        .menu(51)
        .submenu(LINES_MENU),
    );
    // Copiado especial
    r.add(
        cmd("edit.copy_html", "Copiar como HTML", m, |a, _| {
            a.copy_html()
        })
        .scope(ed)
        .tooltip("Formato HTML del portapapeles (con el texto sin formato también)")
        .menu(20)
        .submenu(COPY_MENU),
    );
    r.add(
        cmd(
            "edit.copy_system_encoding",
            "Copiar en la codificación del sistema",
            m,
            |a, ctx| a.copy_system_encoding(ctx),
        )
        .scope(ed)
        .tooltip("Los caracteres que la página de códigos del sistema no tiene se copian como «?»")
        .menu(20)
        .submenu(COPY_MENU),
    );
    r.add(
        cmd(
            "edit.copy_with_wraps",
            "Copiar con saltos en los puntos de ajuste",
            m,
            |a, ctx| {
                let t = &a.tabs[a.active];
                match t.ed.text_with_wrap_breaks(&t.doc) {
                    Ok(s) => {
                        ctx.copy_text(s);
                        a.set_message("Copiado con un salto de línea en cada punto de ajuste");
                    }
                    Err(e) => a.set_message(e),
                }
            },
        )
        .scope(ed)
        .menu(20)
        .submenu(COPY_MENU),
    );
    // Pegado especial (ws_commands.rs has the first ones).
    r.add(
        cmd(
            "edit.paste_html",
            "Pegar el HTML del portapapeles",
            m,
            |a, _| a.paste_html(),
        )
        .scope(ed)
        .enabled(editable)
        .tooltip("Pega el código HTML que otra aplicación copió (por ejemplo, un navegador)")
        .menu(20)
        .submenu(PASTE_MENU),
    );
    r.add(
        cmd(
            "edit.paste_system_encoding",
            "Pegar en la codificación del sistema",
            m,
            |a, ctx| a.request_paste(ctx, PasteMode::SystemEncoding),
        )
        .scope(ed)
        .enabled(editable)
        .menu(20)
        .submenu(PASTE_MENU),
    );
    // Insertar: accents and symbols.
    for (i, (id, name, key)) in ACCENT_CMDS.iter().enumerate() {
        fn run(a: &mut MyEditApp, _: &Context, i: usize) {
            let accent = ACCENTS[i].0;
            let t = &mut a.tabs[a.active];
            t.ed.set_accent(Some(accent));
            a.set_message(format!(
                "Acento {} ({accent}): escribe la letra",
                ACCENTS[i].2
            ));
        }
        let mut c = Command::with_arg(id, name, m, run, i)
            .scope(ed)
            .enabled(editable)
            .menu(36)
            .submenu(INSERT_MENU);
        if let Some(k) = key {
            c = c.keys(&[k]);
        }
        r.add(c);
    }
    r.add(
        cmd("insert.symbol", "Símbolos y diacríticos…", m, |a, _| {
            a.nav.symbols_open = true
        })
        .enabled(editable)
        .menu(36)
        .submenu(INSERT_MENU),
    );
    // Base64 and binary files (Convertir › Codificar y decodificar).
    let c = Menu::Convertir;
    r.add(
        cmd(
            "convert.base64_to_file",
            "Decodificar Base64 a un archivo binario…",
            c,
            |a, _| a.base64_to_file(),
        )
        .tooltip("Decodifica la selección (o todo el documento) y guarda los bytes en un archivo")
        .menu(10)
        .submenu("Codificar y decodificar"),
    );
    r.add(
        cmd(
            "convert.base64_from_file",
            "Codificar un archivo binario en Base64…",
            c,
            |a, _| a.base64_from_file(),
        )
        .enabled(editable)
        .tooltip("Inserta en el cursor el contenido de un archivo codificado en Base64")
        .menu(10)
        .submenu("Codificar y decodificar"),
    );
    // Any tab's bytes as they are (Archivo › Archivo actual).
    r.add(
        cmd(
            "file.save_binary",
            "Guardar como binario…",
            Menu::Archivo,
            |a, _| a.save_binary(),
        )
        .tooltip(
            "Guarda en otro archivo los bytes del documento tal cual (los de la vista \
             hexadecimal): sin convertir la codificación, sin BOM ni fines de línea nuevos",
        )
        .menu(30),
    );
    // Character check (Buscar › Caracteres de aviso).
    r.add(
        cmd(
            "search.character_check",
            "Comprobación de caracteres…",
            Menu::Buscar,
            |a, _| a.start_character_check(),
        )
        .tooltip("Busca caracteres invisibles, de dirección, espacios especiales y letras que se confunden con las latinas")
        .menu(20)
        .submenu(WARN_MENU),
    );
}

// ----------------------------------------------------------------------
// App side
// ----------------------------------------------------------------------

impl MyEditApp {
    /// Where the caret of the active tab is.
    fn nav_here(&self) -> NavPos {
        let t = &self.tabs[self.active];
        NavPos {
            tab: t.id,
            off: t.ed.caret(),
            ver: t.doc.version(),
        }
    }

    /// End of every frame: records jumps of the caret and edits.
    pub(super) fn nav_after_frame(&mut self, ctx: &Context) {
        let cur = self.nav_here();
        let t = &self.tabs[self.active];
        if let Some(line) = t.doc.line_of_offset(cur.off) {
            self.nav.hist.observe(cur, line);
        }
        self.nav_poll(ctx);
        self.nav_windows(ctx);
    }

    /// Moves to a recorded position (its offset follows the edits made
    /// since, when the document knows them).
    fn nav_go(&mut self, p: NavPos) -> bool {
        let Some(i) = self.tab_index(p.tab) else {
            return false;
        };
        if self.active != i {
            self.active = i;
            self.on_tab_switch();
        }
        let t = &mut self.tabs[i];
        let mut offs = [(p.off, false)];
        if p.ver != t.doc.version() && !t.doc.map_offsets_since(p.ver, &mut offs) {
            offs[0].0 = p.off.min(t.doc.byte_len());
        }
        let off = t.doc.floor_char_boundary(offs[0].0.min(t.doc.byte_len()));
        t.ed.set_caret(&mut t.doc, off, false);
        self.focus_editor = true;
        true
    }

    /// Atrás / Adelante.
    pub(super) fn nav_step(&mut self, forward: bool) {
        let alive: Vec<u64> = self.tabs.iter().map(|t| t.id).collect();
        self.nav.hist.retain_tabs(|id| alive.contains(&id));
        let cur = self.nav_here();
        let p = if forward {
            self.nav.hist.forward(cur)
        } else {
            self.nav.hist.back(cur)
        };
        match p {
            Some(p) => {
                self.nav_go(p);
            }
            None => self.set_message(if forward {
                "No hay ninguna posición siguiente"
            } else {
                "No hay ninguna posición anterior"
            }),
        }
    }

    pub(super) fn nav_last_edit(&mut self) {
        let alive: Vec<u64> = self.tabs.iter().map(|t| t.id).collect();
        self.nav.hist.retain_tabs(|id| alive.contains(&id));
        match self.nav.hist.last_edit {
            Some(p) => {
                self.nav_go(p);
            }
            None => self.set_message("Todavía no se ha editado nada"),
        }
    }

    /// "Ir a": a line (and column) or a byte offset.
    pub(super) fn goto_target(&mut self, g: GotoTarget) {
        match g {
            GotoTarget::Line { line, col } => self.goto_line_col(line, col),
            GotoTarget::Byte(b) => {
                let t = &mut self.tabs[self.active];
                let len = t.doc.byte_len();
                let off = t.doc.floor_char_boundary(b.min(len));
                t.ed.set_caret(&mut t.doc, off, false);
                if b > len {
                    self.set_message(format!(
                        "El documento tiene {} bytes: el cursor va al final",
                        crate::format::num(len)
                    ));
                }
                self.focus_editor = true;
            }
        }
    }

    /// Caret to column `col` (characters, 0-based) of the caret's line,
    /// clamped to the line's end.
    pub(super) fn caret_to_column(&mut self, col: u64) {
        let t = &mut self.tabs[self.active];
        let Some(line) = t.doc.line_of_offset(t.ed.caret()) else {
            return;
        };
        let Some(r) = t.doc.line_range(line) else {
            return;
        };
        // Up to 4 bytes per character are read, at most 64 MiB.
        let want = (col.saturating_add(1)).saturating_mul(4).min(64 << 20);
        let bytes = t.doc.bytes(r.start..r.end.min(r.start + want));
        let off = column_offset(&bytes, col);
        let off = t.doc.floor_char_boundary((r.start + off).min(r.end));
        t.ed.set_caret(&mut t.doc, off, false);
    }

    /// Opens a link or file reference found in the text.
    pub(super) fn open_link(&mut self, l: Link) {
        match l {
            Link::Url(u) => match crate::winhelp::classify(&u) {
                Ok(t) => self.open_target(t),
                Err(e) => self.set_message(e),
            },
            Link::Tag(off) => self.code_tag_jump_at(off),
        }
    }

    /// The selections' text (or the caret's line) for the copy variants;
    /// `None` (with a message) when there is nothing or it is too big. The
    /// size is checked before any text is read.
    fn copy_source(&mut self) -> Option<String> {
        let t = &self.tabs[self.active];
        match copy_source_of(&t.doc, &t.ed, crate::editor::COPY_WARN_BYTES) {
            Ok(s) => s,
            Err(n) => {
                self.set_message(format!(
                    "La selección ocupa {}: es demasiado grande para esta copia (máximo {})",
                    crate::format::size(n),
                    crate::format::size(crate::editor::COPY_WARN_BYTES)
                ));
                None
            }
        }
    }

    pub(super) fn copy_html(&mut self) {
        let Some(text) = self.copy_source() else {
            return;
        };
        let html = format!(
            "<pre style=\"font-family: Consolas, 'Courier New', monospace\">{}</pre>",
            myedit_core::transform::encode::html_encode(&text)
        );
        let r = arboard::Clipboard::new().and_then(|mut c| c.set_html(html, Some(text)));
        match r {
            Ok(()) => self.set_message("Copiado como HTML"),
            Err(e) => self.set_message(format!("No se pudo copiar como HTML: {e}")),
        }
    }

    pub(super) fn copy_system_encoding(&mut self, ctx: &Context) {
        let Some(text) = self.copy_source() else {
            return;
        };
        let enc = system_encoding();
        let (s, bad) = through_encoding(&text, enc);
        ctx.copy_text(s);
        self.set_message(if bad == 0 {
            format!("Copiado en {}", enc.name())
        } else {
            format!(
                "Copiado en {}: {} carácter(es) sin equivalente se han copiado como «?»",
                enc.name(),
                crate::format::num(bad as u64)
            )
        });
    }

    /// Text of a paste in the system encoding (PasteMode::SystemEncoding).
    pub(super) fn paste_system_text(&mut self, text: &str) {
        let (s, bad) = through_encoding(text, system_encoding());
        self.insert_text(&s);
        if bad > 0 {
            self.set_message(format!(
                "{} carácter(es) sin equivalente en la codificación del sistema se han pegado como «?»",
                crate::format::num(bad as u64)
            ));
        }
    }

    pub(super) fn paste_html(&mut self) {
        match arboard::Clipboard::new().and_then(|mut c| c.get().html()) {
            Ok(h) if !h.is_empty() => self.insert_text(&h),
            Ok(_) | Err(_) => self.set_message("El portapapeles no tiene contenido HTML"),
        }
    }

    /// "Decodificar Base64 a un archivo binario…": the selection (or the
    /// whole document) decoded in the background into the chosen file.
    pub(super) fn base64_to_file(&mut self) {
        if self.nav.b64_job.is_some() {
            self.set_message("Ya se está decodificando Base64 a un archivo");
            return;
        }
        let t = &mut self.tabs[self.active];
        let s = t.ed.selection();
        let range = if s.is_empty() { 0..t.doc.byte_len() } else { s };
        if range.is_empty() {
            self.set_message("No hay texto Base64 que decodificar");
            return;
        }
        let Some(path) = rfd::FileDialog::new()
            .set_title("Guardar los bytes decodificados")
            .save_file()
        else {
            return;
        };
        if let Some(why) = self.base64_target_refusal(&path) {
            self.set_message(why);
            return;
        }
        let snap = self.tabs[self.active].doc.snapshot();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let gate_tx = tx.clone();
            let target = path.clone();
            let gate = move || {
                let (reply, answer) = channel();
                let _ = gate_tx.send(B64Msg::Ready(target, reply));
                match answer.recv() {
                    Ok(true) => Ok(()),
                    _ => Err(std::io::Error::other(
                        "el archivo se ha abierto en una pestaña mientras se decodificaba",
                    )),
                }
            };
            let r = decode_base64_to(&path, range, |r| snap.bytes(r).into_owned(), gate);
            let _ = tx.send(B64Msg::Done(r));
        });
        self.nav.b64_job = Some(rx);
        self.set_message("Decodificando Base64 en segundo plano…");
    }

    /// "Guardar como binario…": the bytes of the active tab (whatever its
    /// kind: text, hex, read-only, narrowed or a range) written unchanged
    /// to a new file, streamed in the background through the safe save
    /// (temp file + rename, checked again right before the rename).
    pub(super) fn save_binary(&mut self) {
        if self.nav.b64_job.is_some() {
            self.set_message("Ya se está escribiendo un archivo en segundo plano");
            return;
        }
        let Some(path) = rfd::FileDialog::new()
            .set_title("Guardar como binario")
            .save_file()
        else {
            return;
        };
        self.save_binary_to(path);
    }

    /// [`Self::save_binary`] without the dialog.
    pub(super) fn save_binary_to(&mut self, path: PathBuf) {
        if let Some(why) = self.base64_target_refusal(&path) {
            self.set_message(why);
            return;
        }
        let snap = self.tabs[self.active].doc.snapshot();
        let len = snap.len();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let gate_tx = tx.clone();
            let target = path.clone();
            let gate = move || {
                let (reply, answer) = channel();
                let _ = gate_tx.send(B64Msg::Ready(target, reply));
                match answer.recv() {
                    Ok(true) => Ok(()),
                    _ => Err(std::io::Error::other(
                        "el archivo se ha abierto en una pestaña mientras se guardaba",
                    )),
                }
            };
            let r = write_bytes_to(&path, len, |r| snap.bytes(r).into_owned(), gate);
            let _ = tx.send(B64Msg::Done(r));
        });
        self.nav.b64_job = Some(rx);
        self.set_message("Guardando como binario en segundo plano…");
    }

    /// Why the decoded bytes cannot be written to `path`: it is open in a
    /// tab (also as the source file or the extracted copy of a range tab,
    /// compared after resolving links and case), or a write-back into it
    /// is running or queued.
    pub(super) fn base64_target_refusal(&self, path: &Path) -> Option<&'static str> {
        let same = |p: &Path| p == path || super::ws_app::same_file(p, path);
        let open = self.tabs.iter().any(|t| {
            t.doc.path().is_some_and(same)
                || t.range
                    .as_ref()
                    .is_some_and(|r| same(&r.origin) || same(&r.temp))
        });
        if open {
            Some("Ese archivo está abierto en una pestaña: elige otro")
        } else if self.ft_write_busy(path) {
            Some("Se está escribiendo en ese archivo: espera a que termine o elige otro")
        } else {
            None
        }
    }

    /// "Codificar un archivo binario en Base64…": inserted at the caret
    /// (76 characters per line).
    pub(super) fn base64_from_file(&mut self) {
        let Some(path) = rfd::FileDialog::new()
            .set_title("Archivo que codificar en Base64")
            .pick_file()
        else {
            return;
        };
        match encode_file_base64(&path, self.tabs[self.active].doc.newline()) {
            Ok(s) => self.insert_text(&s),
            Err(e) => self.set_message(e),
        }
    }

    /// Stops a running character check and forgets its report.
    pub(super) fn cancel_character_check(&mut self) {
        if let Some(CheckState::Running { cancel, .. }) = &self.nav.check {
            cancel.store(true, Ordering::Relaxed);
        }
        self.nav.check = None;
    }

    pub(super) fn start_character_check(&mut self) {
        self.cancel_character_check();
        let t = &mut self.tabs[self.active];
        if !matches!(t.doc.load_state(), myedit_core::LoadState::Ready) {
            self.set_message("El documento aún se está cargando");
            return;
        }
        // HTML and CSS documents also get the syntax check.
        let kind =
            t.ws.language
                .as_deref()
                .and_then(crate::markup_check::Kind::of)
                .or_else(|| {
                    crate::highlight::LANGUAGES
                        .get(t.ed.display.hl.language())
                        .and_then(|l| crate::markup_check::Kind::of(l.id))
                })
                .or_else(|| {
                    t.doc
                        .path()
                        .and_then(|p| p.extension())
                        .and_then(|e| crate::markup_check::Kind::of(&e.to_string_lossy()))
                });
        let snap = t.doc.snapshot();
        let (tx, rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let c = cancel.clone();
        std::thread::spawn(move || {
            let mut rep = charcheck::scan(snap.len(), |r| snap.bytes(r), &c);
            if let Some(k) = kind.filter(|_| !rep.cancelled) {
                let issues = (snap.len() <= crate::markup_check::MAX_BYTES)
                    .then(|| crate::markup_check::check(k, &snap.text(0..snap.len())));
                rep.syntax = Some((k, issues));
            }
            let _ = tx.send(rep);
        });
        self.nav.check = Some(CheckState::Running {
            tab: t.id,
            name: t.title(),
            cancel,
            rx,
        });
        self.set_message("Comprobando caracteres…");
    }

    /// Results of the background work.
    fn nav_poll(&mut self, ctx: &Context) {
        // The tab of a character check closed: the scan stops and the
        // report goes.
        let check_tab = match &self.nav.check {
            Some(CheckState::Running { tab, .. } | CheckState::Done { tab, .. }) => Some(*tab),
            None => None,
        };
        if check_tab.is_some_and(|id| self.tab_index(id).is_none()) {
            self.cancel_character_check();
        }
        if let Some(rx) = &self.nav.b64_job {
            match rx.try_recv() {
                Ok(B64Msg::Ready(path, reply)) => {
                    // Checked again: a tab may have opened the target.
                    let _ = reply.send(self.base64_target_refusal(&path).is_none());
                }
                Ok(B64Msg::Done(r)) => {
                    self.nav.b64_job = None;
                    match r {
                        Ok(m) => self.set_message(m),
                        Err(e) => self.errors.push_back(e),
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(100))
                }
                Err(_) => self.nav.b64_job = None,
            }
        }
        if let Some(CheckState::Running { tab, name, rx, .. }) = &self.nav.check {
            match rx.try_recv() {
                Ok(report) => {
                    let (tab, name) = (*tab, name.clone());
                    self.set_message(report.summary());
                    self.nav.check = Some(CheckState::Done { tab, name, report });
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(100))
                }
                Err(_) => self.nav.check = None,
            }
        }
    }

    /// The symbol window and the character check report.
    fn nav_windows(&mut self, ctx: &Context) {
        if self.nav.symbols_open {
            let mut open = true;
            let mut pick = None;
            egui::Window::new(crate::i18n::tr("Símbolos y diacríticos"))
                .open(&mut open)
                .resizable(true)
                .default_width(420.0)
                .show(ctx, |ui| {
                    ui.label(
                        RichText::new(
                            "Clic para insertar en el cursor. Acentos sobre la siguiente letra: Ctrl+' (agudo) y Ctrl+` (grave); el resto en Editar › Insertar.",
                        )
                        .small()
                        .weak(),
                    );
                    for (group, chars) in SYMBOLS {
                        ui.add_space(4.0);
                        ui.label(RichText::new(*group).strong());
                        ui.horizontal_wrapped(|ui| {
                            for c in chars.chars() {
                                let b = ui.button(RichText::new(c.to_string()).monospace().size(16.0));
                                if b.on_hover_text(format!("U+{:04X}", c as u32)).clicked() {
                                    pick = Some(c);
                                }
                            }
                        });
                    }
                });
            if let Some(c) = pick {
                self.insert_text(&c.to_string());
            }
            self.nav.symbols_open = open;
        }
        let mut close = false;
        let mut jump: Option<(u64, Range<u64>)> = None;
        let mut find_all = false;
        if let Some(CheckState::Done { tab, name, report }) = &self.nav.check {
            let mut open = true;
            egui::Window::new(crate::i18n::tr("Comprobación de caracteres"))
                .open(&mut open)
                .resizable(true)
                .default_width(460.0)
                .show(ctx, |ui| {
                    ui.label(format!("Documento: {name}"));
                    if report.cancelled {
                        ui.label(RichText::new("Comprobación interrumpida: resultados parciales").weak());
                    }
                    if report.total() == 0 {
                        ui.label("No hay caracteres invisibles, de dirección, espacios especiales ni letras que se confundan con las latinas.");
                    } else {
                        egui::Grid::new("charcheck-counts").striped(true).show(ui, |ui| {
                            for (k, n) in &report.counts {
                                ui.label(k.label());
                                ui.label(crate::format::num(*n));
                                ui.end_row();
                            }
                        });
                        ui.separator();
                        ui.label(RichText::new(format!(
                            "Primeros {} (clic para ir):",
                            report.samples.len()
                        )).weak());
                        egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                            for s in &report.samples {
                                let t = format!("byte {}: {}", crate::format::num(s.range.start), s.what);
                                if ui.selectable_label(false, t).clicked() {
                                    jump = Some((*tab, s.range.clone()));
                                }
                            }
                        });
                    }
                    if let Some((k, issues)) = &report.syntax {
                        ui.separator();
                        ui.label(RichText::new(crate::i18n::trf("Sintaxis {}", &[&k.label()])).strong());
                        match issues {
                            None => {
                                ui.label(RichText::new(crate::i18n::tr("Documento demasiado grande para comprobar la sintaxis")).weak());
                            }
                            Some(v) if v.is_empty() => {
                                ui.label(crate::i18n::tr("No se han encontrado problemas de sintaxis."));
                            }
                            Some(v) => {
                                egui::ScrollArea::vertical().id_salt("charcheck-syntax").max_height(200.0).show(ui, |ui| {
                                    for s in v {
                                        let t = format!("byte {}: {}", crate::format::num(s.range.start), s.message);
                                        if ui.selectable_label(false, t).clicked() {
                                            jump = Some((*tab, s.range.clone()));
                                        }
                                    }
                                });
                            }
                        }
                    }
                    ui.horizontal(|ui| {
                        if report.total() > 0 && ui.button("Buscar todos").clicked() {
                            find_all = true;
                        }
                        if ui.button("Cerrar").clicked() {
                            close = true;
                        }
                    });
                });
            close |= !open;
        }
        if let Some((tab, r)) = jump {
            if let Some(i) = self.tab_index(tab) {
                if self.active != i {
                    self.active = i;
                    self.on_tab_switch();
                }
                let t = &mut self.tabs[i];
                let len = t.doc.byte_len();
                let (a, b) = (
                    t.doc.floor_char_boundary(r.start.min(len)),
                    t.doc.floor_char_boundary(r.end.min(len)),
                );
                t.ed.select(&mut t.doc, a..b);
                self.focus_editor = true;
            }
        }
        if find_all {
            self.charcheck_find_all();
        }
        if close {
            self.nav.check = None;
        }
    }

    /// "Buscar todos" of the character check: the checked tab becomes the
    /// active one (switched like any tab change) and its warning characters
    /// are listed.
    pub(super) fn charcheck_find_all(&mut self) {
        if let Some(CheckState::Done { tab, .. }) = &self.nav.check {
            if let Some(i) = self.tab_index(*tab) {
                if self.active != i {
                    self.active = i;
                    self.on_tab_switch();
                }
            }
        }
        self.find_all_with(crate::find::Search {
            kind: crate::find::FindKind::Warning,
            ..crate::find::Search::default()
        });
    }
}

/// Byte ranges the copy variants copy: the non-empty selections, or the
/// caret's whole line when nothing is selected.
fn copy_ranges(doc: &myedit_core::Document, ed: &crate::editor::Editor) -> Vec<Range<u64>> {
    let (list, _) = ed.selection_ranges();
    let mut v: Vec<Range<u64>> = list
        .iter()
        .filter(|r| r.start != r.end)
        .map(|r| r.start.min(r.end)..r.start.max(r.end))
        .collect();
    if v.is_empty() {
        let c = ed.caret();
        if let Some(l) = doc.line_of_offset(c) {
            let a = doc.offset_of_line(l).unwrap_or(c);
            let b = doc.offset_of_line(l + 1).unwrap_or_else(|| doc.byte_len());
            v.push(a..b);
        }
    }
    v
}

/// The text the copy variants copy (selections joined by line breaks),
/// `Ok(None)` when empty, or `Err(bytes)` when it is over `limit` bytes:
/// checked before any of it is read, so Ctrl+A on a multi-GB file does
/// not allocate it on the UI thread.
pub fn copy_source_of(
    doc: &myedit_core::Document,
    ed: &crate::editor::Editor,
    limit: u64,
) -> Result<Option<String>, u64> {
    let ranges = copy_ranges(doc, ed);
    let n: u64 = ranges.iter().map(|r| r.end - r.start).sum();
    if n > limit {
        return Err(n);
    }
    if n == 0 {
        return Ok(None);
    }
    let parts: Vec<String> = ranges
        .into_iter()
        .map(|r| doc.text(r).into_owned())
        .collect();
    Ok(Some(parts.join(doc.newline())))
}

/// Decodes the Base64 text read with `read` (in 1 MiB pieces) into the
/// file at `path`. The bytes go to a temporary file in the same folder that
/// replaces `path` only when the whole text decoded: invalid Base64 (or a
/// failed write) leaves an existing file untouched.
pub fn decode_base64_to(
    path: &Path,
    range: Range<u64>,
    read: impl Fn(Range<u64>) -> Vec<u8>,
    gate: impl FnOnce() -> std::io::Result<()>,
) -> Result<String, String> {
    const STEP: u64 = 1 << 20;
    let mut total = 0u64;
    let r = myedit_core::replace_file_with_gate(
        path,
        |file| {
            let bad = |e: myedit_core::transform::TransformError| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())
            };
            let mut w = BufWriter::new(file);
            let mut d = Base64Decoder::new();
            let mut out = Vec::new();
            let mut pos = range.start;
            while pos < range.end {
                let end = (pos + STEP).min(range.end);
                out.clear();
                d.feed(&read(pos..end), &mut out).map_err(bad)?;
                w.write_all(&out)?;
                total += out.len() as u64;
                pos = end;
            }
            out.clear();
            d.finish(&mut out).map_err(bad)?;
            w.write_all(&out)?;
            total += out.len() as u64;
            w.flush()
        },
        gate,
    );
    match r {
        Ok(()) => Ok(format!(
            "Guardados {} en «{}»",
            crate::format::size(total),
            path.display()
        )),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            Err(format!("No se pudo decodificar el Base64: {e}"))
        }
        Err(e) => Err(format!("No se pudo guardar «{}»:\n{e}", path.display())),
    }
}

/// Writes `len` bytes read in 1 MiB blocks by `read` to `path` through
/// the safe save (`gate` is asked right before the rename).
pub fn write_bytes_to(
    path: &Path,
    len: u64,
    read: impl Fn(Range<u64>) -> Vec<u8>,
    gate: impl FnOnce() -> std::io::Result<()>,
) -> Result<String, String> {
    const STEP: u64 = 1 << 20;
    let r = myedit_core::replace_file_with_gate(
        path,
        |file| {
            let mut w = BufWriter::new(file);
            let mut pos = 0;
            while pos < len {
                let end = (pos + STEP).min(len);
                w.write_all(&read(pos..end))?;
                pos = end;
            }
            w.flush()
        },
        gate,
    );
    match r {
        Ok(()) => Ok(format!(
            "Guardados {} en «{}»",
            crate::format::size(len),
            path.display()
        )),
        Err(e) => Err(format!("No se pudo guardar «{}»:\n{e}", path.display())),
    }
}

/// Base64 of the file at `path`, 76 characters per line ending in `nl`.
pub fn encode_file_base64(path: &PathBuf, nl: &str) -> Result<String, String> {
    let size = fs::metadata(path)
        .map_err(|e| format!("No se pudo leer «{}»: {e}", path.display()))?
        .len();
    if size > MAX_BASE64_FILE {
        return Err(format!(
            "El archivo ocupa {}: el máximo para insertarlo en Base64 es {}",
            crate::format::size(size),
            crate::format::size(MAX_BASE64_FILE)
        ));
    }
    let bytes = fs::read(path).map_err(|e| format!("No se pudo leer «{}»: {e}", path.display()))?;
    let b64 = base64_encode_bytes(&bytes);
    let mut out = String::with_capacity(b64.len() + b64.len() / 76 * nl.len() + nl.len());
    for chunk in b64.as_bytes().chunks(76) {
        out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
        out.push_str(nl);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goto_syntax() {
        assert_eq!(
            parse_goto("120"),
            Ok(GotoTarget::Line {
                line: 119,
                col: None
            })
        );
        assert_eq!(
            parse_goto(" 1.200:5 "),
            Ok(GotoTarget::Line {
                line: 1199,
                col: Some(4)
            })
        );
        assert_eq!(
            parse_goto("7,1"),
            Ok(GotoTarget::Line {
                line: 6,
                col: Some(0)
            })
        );
        assert_eq!(parse_goto("@4096"), Ok(GotoTarget::Byte(4096)));
        assert_eq!(parse_goto("@0x1F"), Ok(GotoTarget::Byte(31)));
        assert_eq!(parse_goto("@ 1_000"), Ok(GotoTarget::Byte(1000)));
        assert!(parse_goto("0").is_err());
        assert!(parse_goto("abc").is_err());
        assert!(parse_goto("5:0").is_err());
        assert!(parse_goto("@x").is_err());
        assert!(parse_goto("").is_err());
    }

    #[test]
    fn copy_variants_check_the_size_before_reading() {
        let mut doc = myedit_core::Document::from_text("uno\ndos\ntres\n");
        let mut ed = crate::editor::Editor::default();
        ed.set_selection_ranges(&mut doc, &[0..3, 4..7], 0);
        assert_eq!(copy_source_of(&doc, &ed, 100), Ok(Some("uno\ndos".into())));
        assert_eq!(
            copy_source_of(&doc, &ed, 5),
            Err(6),
            "over the limit: refused"
        );
        // Nothing selected: the caret's line, with the same check.
        ed.set_selection_ranges(&mut doc, std::slice::from_ref(&(5..5)), 0);
        assert_eq!(copy_source_of(&doc, &ed, 100), Ok(Some("dos\n".into())));
        assert_eq!(copy_source_of(&doc, &ed, 3), Err(4));
        let empty = myedit_core::Document::from_text("");
        assert_eq!(
            copy_source_of(&empty, &crate::editor::Editor::default(), 9),
            Ok(None)
        );
    }

    #[test]
    fn columns_count_characters() {
        assert_eq!(column_offset("añb€c".as_bytes(), 0), 0);
        assert_eq!(column_offset("añb€c".as_bytes(), 2), 3);
        assert_eq!(column_offset("añb€c".as_bytes(), 4), 7);
        assert_eq!(column_offset("añb€c".as_bytes(), 9), 8);
        assert_eq!(column_offset(b"\xFF\xFEa", 2), 2);
        assert_eq!(column_offset(b"", 3), 0);
    }

    /// The "Ir a" parser never panics on short strings of its own pieces.
    #[test]
    fn goto_parser_survives_every_short_string() {
        let pieces = [
            "", "@", "0x", "0X", "1", "9", ":", ",", ".", " ", "_", "-", "ñ", "€", "f", "'",
        ];
        for a in pieces {
            for b in pieces {
                for c in pieces {
                    for d in pieces {
                        let _ = parse_goto(&format!("{a}{b}{c}{d}"));
                    }
                }
            }
        }
        assert!(parse_goto("99999999999999999999999").is_err());
        assert!(parse_goto("@0x").is_err());
        assert!(parse_goto("ñ:€").is_err());
    }

    /// A whole app on a temporary session folder.
    fn app(name: &str) -> (MyEditApp, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "myedit-nav-{name}-{}-{}",
            std::process::id(),
            crate::insert::uuid_v4()
        ));
        fs::create_dir_all(root.join("session")).unwrap();
        crate::session::set_test_root(&root);
        let ctx = Context::default();
        let ep = crate::instance::Endpoint::named(&format!("ut-{}", crate::insert::uuid_v4()));
        let app = MyEditApp::new(&ctx, crate::instance::Launch::default(), ep);
        (app, root)
    }

    /// The decoded bytes never go into a file open in a tab, however its
    /// path is spelled.
    #[test]
    fn base64_target_refuses_open_files() {
        let (mut a, root) = app("b64-target");
        let f = root.join("abierto.bin");
        fs::write(&f, b"datos").unwrap();
        a.open_path(f.clone());
        assert!(a.tabs.iter().any(|t| t.doc.path() == Some(f.as_path())));
        assert!(a.base64_target_refusal(&f).is_some());
        // Another spelling of the same file.
        let other = root.join("session").join("..").join("abierto.bin");
        assert!(a.base64_target_refusal(&other).is_some(), "canonicalised");
        #[cfg(windows)]
        assert!(
            a.base64_target_refusal(&root.join("ABIERTO.BIN")).is_some(),
            "case-insensitive volume"
        );
        assert!(a.base64_target_refusal(&root.join("nuevo.bin")).is_none());
        let _ = fs::remove_dir_all(&root);
    }

    /// Closing the tab of a running character check stops it.
    #[test]
    fn closing_the_tab_cancels_the_character_check() {
        let (mut a, root) = app("check-close");
        let ctx = Context::default();
        a.new_tab();
        let i = a.tabs.len() - 1;
        a.active = i;
        a.tabs[i].doc.insert(0, &"x".repeat(1 << 16)).unwrap();
        let id = a.tabs[i].id;
        a.start_character_check();
        let cancel = match &a.nav.check {
            Some(CheckState::Running { tab, cancel, .. }) => {
                assert_eq!(*tab, id);
                cancel.clone()
            }
            _ => panic!("check not running"),
        };
        a.close_tab(i);
        a.nav_poll(&ctx);
        assert!(a.nav.check.is_none(), "report gone");
        assert!(cancel.load(Ordering::Relaxed), "scan told to stop");
        let _ = fs::remove_dir_all(&root);
    }

    /// A Tag Link 100 KB into a line opens its file (only the first
    /// 64 KiB of the line used to be read).
    #[test]
    fn tag_links_far_into_a_long_line_open() {
        let (mut a, root) = app("tag-far");
        let target = root.join("objetivo.txt");
        fs::write(&target, "uno\ndos\ntres\n").unwrap();
        a.new_tab();
        let i = a.tabs.len() - 1;
        a.active = i;
        let pad = "x".repeat(100_000);
        let line = format!("{pad} {}:2 fin", target.display());
        a.tabs[i].doc.insert(0, &line).unwrap();
        let at = pad.len() as u64 + 3;
        assert!(matches!(
            crate::links::link_at(&a.tabs[i].doc, at),
            Some(Link::Tag(_))
        ));
        a.open_link(Link::Tag(at));
        let t = &a.tabs[a.active];
        assert!(
            t.doc
                .path()
                .is_some_and(|p| super::super::ws_app::same_file(p, &target)),
            "opened {:?}",
            t.doc.path()
        );
        let _ = fs::remove_dir_all(&root);
    }

    fn pos(tab: u64, off: u64) -> NavPos {
        NavPos { tab, off, ver: 1 }
    }

    #[test]
    fn history_records_jumps_and_steps_back_and_forward() {
        let mut h = NavHistory::default();
        h.observe(pos(1, 0), 0);
        h.observe(pos(1, 50), 3); // small move: not a jump
        assert!(!h.can_back());
        h.observe(pos(1, 9000), 500); // jump
        assert!(h.can_back());
        h.observe(pos(2, 10), 1); // another tab
        let p = h.back(pos(2, 10)).unwrap();
        assert_eq!(p, pos(1, 9000));
        h.observe(p, 500);
        let p = h.back(p).unwrap();
        assert_eq!(p, pos(1, 50));
        assert!(!h.can_back());
        h.observe(p, 3);
        assert_eq!(h.forward(p), Some(pos(1, 9000)));
        assert_eq!(h.forward(pos(1, 9000)), Some(pos(2, 10)));
        assert!(!h.can_forward());
        // A new jump clears the forward list.
        h.back(pos(2, 10));
        h.observe(pos(1, 9000), 500);
        h.observe(pos(1, 0), 0);
        assert!(!h.can_forward());
        h.retain_tabs(|t| t == 2);
        assert!(!h.can_back());
    }

    #[test]
    fn history_is_bounded_and_tracks_the_last_edit() {
        let mut h = NavHistory::default();
        for i in 0..(MAX_HISTORY as u64 + 20) {
            h.observe(pos(1, i * 1000), i * 100);
        }
        assert_eq!(h.back.len(), MAX_HISTORY);
        let mut h = NavHistory::default();
        h.observe(
            NavPos {
                tab: 1,
                off: 5,
                ver: 1,
            },
            0,
        );
        assert_eq!(h.last_edit, None);
        h.observe(
            NavPos {
                tab: 1,
                off: 6,
                ver: 2,
            },
            0,
        );
        assert_eq!(
            h.last_edit,
            Some(NavPos {
                tab: 1,
                off: 6,
                ver: 2
            })
        );
        // Switching to a tab with another version is not an edit.
        h.observe(
            NavPos {
                tab: 2,
                off: 0,
                ver: 9,
            },
            0,
        );
        assert_eq!(h.last_edit.unwrap().tab, 1);
    }

    #[test]
    fn system_encoding_round_trip() {
        let (s, bad) = through_encoding("año € 漢", encoding_rs::WINDOWS_1252);
        assert_eq!(s, "año € ?");
        assert_eq!(bad, 1);
        assert_eq!(
            through_encoding("漢字", encoding_rs::UTF_8),
            ("漢字".into(), 0)
        );
        assert_eq!(encoding_for_codepage(1251), encoding_rs::WINDOWS_1251);
        assert_eq!(encoding_for_codepage(932), encoding_rs::SHIFT_JIS);
        assert_eq!(encoding_for_codepage(1), encoding_rs::WINDOWS_1252);
        let _ = system_encoding();
    }

    fn decode_ok(
        path: &Path,
        range: Range<u64>,
        read: impl Fn(Range<u64>) -> Vec<u8>,
    ) -> Result<String, String> {
        decode_base64_to(path, range, read, || Ok(()))
    }

    /// "Guardar como binario": the bytes unchanged, in blocks, through the
    /// safe save; refused at the last moment by the gate.
    #[test]
    fn save_binary_writes_the_bytes_as_they_are() {
        let dir = std::env::temp_dir().join(format!("myedit-sbin-{}", crate::insert::uuid_v4()));
        fs::create_dir_all(&dir).unwrap();
        let out = dir.join("copia.bin");
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 253) as u8).collect();
        let m = write_bytes_to(
            &out,
            data.len() as u64,
            |r| data[r.start as usize..r.end as usize].to_vec(),
            || Ok(()),
        )
        .unwrap();
        assert!(m.contains("copia.bin"));
        assert_eq!(fs::read(&out).unwrap(), data);
        let r = write_bytes_to(
            &out,
            3,
            |_| b"xyz".to_vec(),
            || Err(std::io::Error::other("no")),
        );
        assert!(r.is_err());
        assert_eq!(fs::read(&out).unwrap().len(), data.len());
        let _ = fs::remove_dir_all(&dir);
    }

    /// The target is checked again right before the rename (0.7.0
    /// review): a refusal then leaves the file as it was.
    #[test]
    fn base64_to_file_is_checked_before_the_rename() {
        let dir = std::env::temp_dir().join(format!("myedit-b64g-{}", crate::insert::uuid_v4()));
        fs::create_dir_all(&dir).unwrap();
        let out = dir.join("destino.bin");
        fs::write(&out, b"original").unwrap();
        let good = b"Zm9v";
        let r = decode_base64_to(
            &out,
            0..4,
            |r| good[r.start as usize..r.end as usize].to_vec(),
            || Err(std::io::Error::other("abierto en una pestaña")),
        );
        assert!(r.is_err_and(|e| e.contains("abierto en una pestaña")));
        assert_eq!(fs::read(&out).unwrap(), b"original");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "temp file removed");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn base64_files_both_ways() {
        let dir = std::env::temp_dir().join(format!("myedit-b64-{}", crate::insert::uuid_v4()));
        fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("datos.bin");
        let bytes: Vec<u8> = (0..=255u8).cycle().take(5000).collect();
        fs::write(&bin, &bytes).unwrap();
        let text = encode_file_base64(&bin, "\r\n").unwrap();
        assert!(text.lines().all(|l| l.len() <= 76));
        let out = dir.join("salida.bin");
        let tb = text.as_bytes();
        let m = decode_ok(&out, 0..tb.len() as u64, |r| {
            tb[r.start as usize..r.end as usize].to_vec()
        })
        .unwrap();
        assert!(m.contains("salida.bin"));
        assert_eq!(fs::read(&out).unwrap(), bytes);
        // Invalid input: an error and no file left behind.
        let bad = b"Zm9v!!";
        let out2 = dir.join("mal.bin");
        assert!(decode_ok(&out2, 0..bad.len() as u64, |r| bad
            [r.start as usize..r.end as usize]
            .to_vec())
        .is_err());
        assert!(!out2.exists());
        // An existing file survives a failed decode (it used to be
        // truncated by File::create and then deleted).
        fs::write(&out2, b"original").unwrap();
        assert!(decode_ok(&out2, 0..bad.len() as u64, |r| bad
            [r.start as usize..r.end as usize]
            .to_vec())
        .is_err());
        assert_eq!(fs::read(&out2).unwrap(), b"original");
        let short = b"Zm9v=";
        assert!(
            decode_ok(&out2, 0..5, |r| short[r.start as usize..r.end as usize]
                .to_vec())
            .is_err()
        );
        assert_eq!(fs::read(&out2).unwrap(), b"original");
        // A good decode replaces it.
        let good = b"Zm9v";
        decode_ok(&out2, 0..4, |r| {
            good[r.start as usize..r.end as usize].to_vec()
        })
        .unwrap();
        assert_eq!(fs::read(&out2).unwrap(), b"foo");
        let left: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left.len(), 3, "no temporary files left: {left:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}
