//! Commands and dialogs of the display options (menu Ver: highlighting,
//! wrap modes, marks, line numbers, ruler, guides, tabs, font, full
//! screen; menu Buscar: matching brackets).
//!
//! Child module of `app`; registered from `build_registry`. The dialogs
//! keep their state in egui's memory, so the app struct is untouched.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use eframe::egui::{self, Context, Id, RichText, ViewportCommand, WindowLevel};

use super::app_commands::AppRegistry;
use super::{MyEditApp, WRAP_LIMIT};
use crate::commands::{Command, Menu, Scope};
use crate::display::{self, parse_columns, Marks, PageSetup, Paper, WrapMode};
use crate::highlight::LANGUAGES;
use crate::theme_colors::{self, ELEMENTS};

type A = MyEditApp;

fn cmd(id: &'static str, name: &'static str, m: Menu, run: fn(&mut A, &Context)) -> Command<A> {
    Command::new(id, name, m, run)
}

const WRAP: &str = "Modo de ajuste";
const MARKS: &str = "Marcas";
const SYNTAX: &str = "Resaltado";
const TABS: &str = "Tabulación y sangría";

static FULLSCREEN: AtomicBool = AtomicBool::new(false);
static ON_TOP: AtomicBool = AtomicBool::new(false);

/// A dialog of this module (one at a time), kept in egui's memory.
#[derive(Clone, Debug)]
enum DisplayDialog {
    Guides {
        input: String,
        error: Option<String>,
    },
    WrapColumn {
        input: String,
        error: Option<String>,
    },
    Font {
        fonts: Vec<(String, std::path::PathBuf)>,
        error: Option<String>,
    },
    Page {
        page: PageSetup,
    },
    Colors {
        /// Theme being edited.
        dark: bool,
    },
}

fn dialog_id() -> Id {
    Id::unique("myedit-display-dialog")
}

fn open_dialog(ctx: &Context, d: DisplayDialog) {
    ctx.data_mut(|m| m.insert_temp(dialog_id(), Some(d)));
}

fn changed(a: &mut A, ctx: &Context) {
    a.mark_settings(ctx.input(|i| i.time));
}

fn wrap_allowed(a: &A) -> Result<(), &'static str> {
    if a.tabs[a.active].doc.byte_len() > WRAP_LIMIT {
        Err("El ajuste de línea se desactiva en archivos de más de 50 MB para que el desplazamiento siga siendo instantáneo.")
    } else {
        Ok(())
    }
}

fn lang_of(a: &A) -> usize {
    a.tabs[a.active].ed.display.hl.language()
}

/// `(ids, names)` of the per-language highlight commands.
fn syntax_names() -> &'static (Vec<&'static str>, Vec<&'static str>) {
    static N: OnceLock<(Vec<&'static str>, Vec<&'static str>)> = OnceLock::new();
    N.get_or_init(|| {
        let ids = LANGUAGES
            .iter()
            .map(|l| &*Box::leak(format!("view.syntax.{}", l.id).into_boxed_str()))
            .collect();
        let names = LANGUAGES
            .iter()
            .map(|l| &*Box::leak(format!("Resaltado: {}", l.name).into_boxed_str()))
            .collect();
        (ids, names)
    })
}

macro_rules! toggle {
    ($r:expr, $id:expr, $name:expr, $group:expr, $sub:expr, $($field:ident).+) => {
        let mut c = cmd($id, $name, Menu::Ver, |a, ctx| {
            a.settings.display.$($field).+ = !a.settings.display.$($field).+;
            changed(a, ctx);
        })
        .checked(|a| a.settings.display.$($field).+)
        .menu($group);
        if let Some(s) = $sub {
            c = c.submenu(s);
        }
        $r.add(c);
    };
}

pub(super) fn register(r: &mut AppRegistry) {
    let none: Option<&'static str> = None;
    // --- Wrap modes (Ver, next to "Ajuste de línea") ---
    r.add(
        cmd(
            "view.wrap.none",
            "Sin ajuste de línea",
            Menu::Ver,
            |a, ctx| {
                a.settings.word_wrap = false;
                changed(a, ctx);
            },
        )
        .radio(|a| !a.settings.word_wrap || wrap_allowed(a).is_err())
        .menu(11)
        .submenu(WRAP),
    );
    r.add(
        cmd(
            "view.wrap.window",
            "Ajustar al ancho de la ventana",
            Menu::Ver,
            |a, ctx| {
                a.settings.word_wrap = true;
                a.settings.display.wrap_mode = WrapMode::Window;
                changed(a, ctx);
            },
        )
        .enabled(wrap_allowed)
        .radio(|a| {
            a.settings.word_wrap
                && wrap_allowed(a).is_ok()
                && a.settings.display.wrap_mode == WrapMode::Window
        })
        .menu(11)
        .submenu(WRAP),
    );
    r.add(
        cmd(
            "view.wrap.column",
            "Ajustar a un número de columnas",
            Menu::Ver,
            |a, ctx| {
                a.settings.word_wrap = true;
                a.settings.display.wrap_mode = WrapMode::Column;
                changed(a, ctx);
            },
        )
        .enabled(wrap_allowed)
        .radio(|a| {
            a.settings.word_wrap
                && wrap_allowed(a).is_ok()
                && a.settings.display.wrap_mode == WrapMode::Column
        })
        .menu(11)
        .submenu(WRAP),
    );
    r.add(
        cmd(
            "view.wrap.page",
            "Ajustar al ancho de la página",
            Menu::Ver,
            |a, ctx| {
                a.settings.word_wrap = true;
                a.settings.display.wrap_mode = WrapMode::Page;
                changed(a, ctx);
            },
        )
        .enabled(wrap_allowed)
        .radio(|a| {
            a.settings.word_wrap
                && wrap_allowed(a).is_ok()
                && a.settings.display.wrap_mode == WrapMode::Page
        })
        .tooltip("Ajusta al ancho imprimible de la página configurada en «Página…».")
        .menu(11)
        .submenu(WRAP),
    );
    r.add(
        cmd("view.wrap.page_setup", "Página…", Menu::Ver, |a, ctx| {
            let page = a.settings.display.page;
            open_dialog(ctx, DisplayDialog::Page { page });
        })
        .menu(12)
        .submenu(WRAP),
    );
    r.add(
        cmd(
            "view.wrap.set_column",
            "Columnas del ajuste…",
            Menu::Ver,
            |a, ctx| {
                let input = a.settings.display.wrap_col().to_string();
                open_dialog(ctx, DisplayDialog::WrapColumn { input, error: None });
            },
        )
        .menu(12)
        .submenu(WRAP),
    );
    r.add(
        cmd(
            "view.wrap.indent",
            "Sangría del ajuste",
            Menu::Ver,
            |a, ctx| {
                a.settings.display.wrap_indent = !a.settings.display.wrap_indent;
                changed(a, ctx);
            },
        )
        .checked(|a| a.settings.display.wrap_indent)
        .tooltip("Las líneas ajustadas continúan con la sangría de la línea.")
        .menu(12)
        .submenu(WRAP),
    );
    r.add_widget(Menu::Ver, Some(WRAP), 13, |a, ui| {
        ui.label(
            RichText::new(format!("Columnas: {}", a.settings.display.wrap_col()))
                .small()
                .weak(),
        );
    });

    // --- Marks (shown with "Mostrar espacios en blanco") ---
    const MARK_NAMES: [(&str, &str); 6] = [
        ("view.marks.spaces", "Marcas: espacios"),
        ("view.marks.tabs", "Marcas: tabuladores"),
        (
            "view.marks.eol",
            "Marcas: fin de línea (CR+LF ↵, LF ↓, CR ←)",
        ),
        ("view.marks.eof", "Marcas: fin del archivo"),
        ("view.marks.control", "Marcas: caracteres de control"),
        (
            "view.marks.wide",
            "Marcas: espacios anchos y de no separación",
        ),
    ];
    fn run_mark(a: &mut A, ctx: &Context, i: usize) {
        let f = MARK_FIELDS[i];
        let v = f(&mut a.settings.display.marks);
        *v = !*v;
        changed(a, ctx);
    }
    const MARK_FIELDS: [fn(&mut Marks) -> &mut bool; 6] = [
        |m| &mut m.spaces,
        |m| &mut m.tabs,
        |m| &mut m.eol,
        |m| &mut m.eof,
        |m| &mut m.control,
        |m| &mut m.wide,
    ];
    const MARK_CHECKS: [fn(&A) -> bool; 6] = [
        |a| a.settings.display.marks.spaces,
        |a| a.settings.display.marks.tabs,
        |a| a.settings.display.marks.eol,
        |a| a.settings.display.marks.eof,
        |a| a.settings.display.marks.control,
        |a| a.settings.display.marks.wide,
    ];
    for (i, (id, name)) in MARK_NAMES.iter().enumerate() {
        r.add(
            Command::with_arg(id, name, Menu::Ver, run_mark, i)
                .checked(MARK_CHECKS[i])
                .tooltip("Se dibujan con «Mostrar espacios en blanco» activado.")
                .menu(12)
                .submenu(MARKS),
        );
    }

    // --- Line numbers, ruler, guides, highlights ---
    toggle!(
        r,
        "view.line_numbers",
        "Números de línea",
        13,
        none,
        line_numbers
    );
    toggle!(
        r,
        "view.relative_numbers",
        "Números de línea relativos",
        13,
        none,
        relative_numbers
    );
    toggle!(r, "view.ruler", "Regla", 13, none, ruler);
    toggle!(
        r,
        "view.current_line",
        "Resaltar la línea actual",
        13,
        none,
        current_line
    );
    toggle!(
        r,
        "view.indent_guides",
        "Guías de sangría",
        13,
        none,
        indent_guides
    );
    toggle!(
        r,
        "view.column_guides",
        "Guías de columna",
        13,
        none,
        column_guides_on
    );
    r.add(
        cmd(
            "view.column_guides.edit",
            "Columnas de las guías…",
            Menu::Ver,
            |a, ctx| {
                let input = a
                    .settings
                    .display
                    .column_guides
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                open_dialog(ctx, DisplayDialog::Guides { input, error: None });
            },
        )
        .menu(13),
    );
    toggle!(
        r,
        "view.highlight_word",
        "Resaltar la palabra bajo el cursor",
        13,
        none,
        highlight_word
    );
    toggle!(
        r,
        "view.change_marks",
        "Marcar las líneas cambiadas",
        13,
        none,
        change_marks
    );
    toggle!(
        r,
        "view.bracket_match",
        "Resaltar paréntesis parejos",
        13,
        none,
        bracket_match
    );

    // --- Syntax highlighting ---
    toggle!(
        r,
        "view.syntax",
        "Resaltado de sintaxis",
        14,
        Some(SYNTAX),
        syntax
    );
    r.add(
        cmd(
            "view.syntax.auto",
            "Resaltado: automático (por extensión)",
            Menu::Ver,
            |a, _| {
                a.set_tab_language(a.active, None);
            },
        )
        .radio(|a| a.tabs[a.active].ed.display.hl.manual().is_none())
        .menu(15)
        .submenu(SYNTAX),
    );
    fn run_lang(a: &mut A, _: &Context, i: usize) {
        a.set_tab_language(a.active, Some(i));
        a.settings.display.syntax = true;
        a.set_message(format!("Resaltado: {}", display::language_name(i)));
    }
    let (ids, names) = syntax_names();
    for i in 0..LANGUAGES.len() {
        // In the palette; the menu shows them as a radio list (widget).
        r.add(Command::with_arg(ids[i], names[i], Menu::Ver, run_lang, i));
    }
    r.add_widget(Menu::Ver, Some(SYNTAX), 16, |a, ui| {
        let cur = lang_of(a);
        let manual = a.tabs[a.active].ed.display.hl.manual();
        for (i, l) in LANGUAGES.iter().enumerate() {
            let sel = manual == Some(i) || (manual.is_none() && cur == i);
            let label = if manual.is_none() && cur == i {
                format!("{} (detectado)", l.name)
            } else {
                l.name.to_string()
            };
            if ui.radio(sel, label).clicked() {
                a.set_tab_language(a.active, Some(i));
                a.settings.display.syntax = true;
                ui.close();
            }
        }
    });

    // --- Tabs and indentation (per language of the active document) ---
    fn set_tab(a: &mut A, ctx: &Context, w: u32) {
        let lang = lang_of(a);
        a.settings.display.set_tab_width_for(lang, w);
        a.set_message(format!(
            "Tabulación de {}: {w} columnas",
            display::language_name(lang)
        ));
        changed(a, ctx);
    }
    const TAB_TIP: &str = "Se aplica al lenguaje del documento activo (Ver › Resaltado).";
    r.add(
        cmd(
            "view.tab.2",
            "Ancho de tabulación: 2",
            Menu::Ver,
            |a, c| set_tab(a, c, 2),
        )
        .radio(|a| a.settings.display.indent_for(lang_of(a)).0 == 2)
        .tooltip(TAB_TIP)
        .menu(17)
        .submenu(TABS),
    );
    r.add(
        cmd(
            "view.tab.4",
            "Ancho de tabulación: 4",
            Menu::Ver,
            |a, c| set_tab(a, c, 4),
        )
        .radio(|a| a.settings.display.indent_for(lang_of(a)).0 == 4)
        .tooltip(TAB_TIP)
        .menu(17)
        .submenu(TABS),
    );
    r.add(
        cmd(
            "view.tab.8",
            "Ancho de tabulación: 8",
            Menu::Ver,
            |a, c| set_tab(a, c, 8),
        )
        .radio(|a| a.settings.display.indent_for(lang_of(a)).0 == 8)
        .tooltip(TAB_TIP)
        .menu(17)
        .submenu(TABS),
    );
    r.add(
        cmd(
            "view.tab.spaces",
            "Insertar espacios en lugar de tabuladores",
            Menu::Ver,
            |a, ctx| {
                let lang = lang_of(a);
                let on = !a.settings.display.indent_for(lang).1;
                a.settings.display.set_insert_spaces_for(lang, on);
                changed(a, ctx);
            },
        )
        .checked(|a| a.settings.display.indent_for(lang_of(a)).1)
        .tooltip(TAB_TIP)
        .menu(18)
        .submenu(TABS),
    );
    r.add_widget(Menu::Ver, Some(TABS), 19, |a, ui| {
        let lang = lang_of(a);
        let (w, sp) = a.settings.display.indent_for(lang);
        ui.label(
            RichText::new(format!(
                "{}: {w} columnas, {}",
                display::language_name(lang),
                if sp { "espacios" } else { "tabuladores" }
            ))
            .small()
            .weak(),
        );
    });

    // --- Theme colours (in Ver › Tema) ---
    r.add(
        cmd(
            "view.theme_colors",
            "Colores del tema…",
            Menu::Ver,
            |_, ctx| {
                let dark = ctx.theme() == egui::Theme::Dark;
                open_dialog(ctx, DisplayDialog::Colors { dark });
            },
        )
        .menu(40)
        .submenu("Tema"),
    );

    // Sort tabs (Ventana): one implementation, in ws_commands.rs (name,
    // path, type, modification date; pinned tabs first).

    // --- Font ---
    r.add(
        cmd("view.font", "Fuente…", Menu::Ver, |_, ctx| {
            open_dialog(
                ctx,
                DisplayDialog::Font {
                    fonts: display::font_candidates(),
                    error: None,
                },
            );
        })
        .menu(35)
        .submenu(FONT_MENU),
    );

    // --- Font for other scripts and rendering (0.8.0) ---
    r.add(
        cmd(
            "view.fallback_font",
            "Fuente para otros alfabetos…",
            Menu::Ver,
            |a, ctx| {
                if let Some(p) = rfd::FileDialog::new()
                    .set_title(crate::i18n::tr("Fuente para otros alfabetos"))
                    .add_filter("Fuentes", &["ttf", "otf", "ttc"])
                    .pick_file()
                {
                    a.set_fallback_font(ctx, Some(p));
                }
            },
        )
        .tooltip("Fuente para los caracteres que no tiene la del texto (chino, japonés, coreano, árabe, hebreo…)")
        .menu(36)
        .submenu(FONT_MENU),
    );
    r.add(
        cmd(
            "view.fallback_font_reset",
            "Quitar la fuente para otros alfabetos",
            Menu::Ver,
            |a, ctx| a.set_fallback_font(ctx, None),
        )
        .enabled(|a| {
            if a.settings.display.fallback_font.is_some() {
                Ok(())
            } else {
                Err("No hay fuente para otros alfabetos")
            }
        })
        .menu(36)
        .submenu(FONT_MENU),
    );
    r.add(
        cmd(
            "view.render_hinting",
            "Texto ajustado a los píxeles",
            Menu::Ver,
            |a, ctx| a.set_render(ctx, |r| r.hinting = !r.hinting),
        )
        .tooltip("Ajusta el contorno de las letras a la rejilla de píxeles: texto más nítido")
        .checked(|a| a.settings.display.render.hinting)
        .menu(37)
        .submenu(FONT_MENU),
    );
    r.add(
        cmd(
            "view.render_subpixel",
            "Posición de las letras por subpíxeles",
            Menu::Ver,
            |a, ctx| a.set_render(ctx, |r| r.subpixel = !r.subpixel),
        )
        .tooltip("Coloca las letras en fracciones de píxel: espaciado más regular, algo más suave")
        .checked(|a| a.settings.display.render.subpixel)
        .menu(37)
        .submenu(FONT_MENU),
    );
    r.add(
        cmd(
            "view.render_antialias",
            "Suavizado de bordes",
            Menu::Ver,
            |a, ctx| a.set_render(ctx, |r| r.antialias = !r.antialias),
        )
        .tooltip("Bordes suavizados en líneas y formas (sin él, bordes de píxel duro)")
        .checked(|a| a.settings.display.render.antialias)
        .menu(37)
        .submenu(FONT_MENU),
    );

    // --- Window ---
    r.add(
        cmd(
            "view.fullscreen",
            "Pantalla completa",
            Menu::Ver,
            |_, ctx| {
                let on = !FULLSCREEN.load(Ordering::Relaxed);
                FULLSCREEN.store(on, Ordering::Relaxed);
                ctx.send_viewport_cmd(ViewportCommand::Fullscreen(on));
            },
        )
        .keys(&["F11"])
        .checked(|_| FULLSCREEN.load(Ordering::Relaxed))
        .menu(50),
    );
    r.add(
        cmd(
            "view.always_on_top",
            "Siempre encima",
            Menu::Ver,
            |_, ctx| {
                let on = !ON_TOP.load(Ordering::Relaxed);
                ON_TOP.store(on, Ordering::Relaxed);
                ctx.send_viewport_cmd(ViewportCommand::WindowLevel(if on {
                    WindowLevel::AlwaysOnTop
                } else {
                    WindowLevel::Normal
                }));
            },
        )
        .checked(|_| ON_TOP.load(Ordering::Relaxed))
        .menu(50),
    );
    r.add(
        cmd(
            "view.char_code",
            "Código del carácter bajo el cursor",
            Menu::Ver,
            |a, _| {
                let t = &a.tabs[a.active];
                let m = char_code_text(&t.doc, t.ed.caret());
                a.set_message(m);
            },
        )
        .keys(&["Ctrl+I"])
        .menu(52),
    );

    // --- Matching brackets (Buscar, next to "Ir a la línea") ---
    r.add(
        cmd(
            "search.goto_bracket",
            "Ir al paréntesis pareja",
            Menu::Buscar,
            |a, _| {
                let t = &mut a.tabs[a.active];
                if let Err(e) = t.ed.goto_bracket(&mut t.doc, false) {
                    a.set_message(e);
                }
            },
        )
        .keys(&["Ctrl+]"])
        .scope(Scope::Editor)
        .menu(30),
    );
    r.add(
        cmd(
            "search.select_to_bracket",
            "Seleccionar hasta el paréntesis pareja",
            Menu::Buscar,
            |a, _| {
                let t = &mut a.tabs[a.active];
                if let Err(e) = t.ed.goto_bracket(&mut t.doc, true) {
                    a.set_message(e);
                }
            },
        )
        .keys(&["Ctrl+Shift+]"])
        .scope(Scope::Editor)
        .menu(30),
    );
}

/// Short form for the status bar: `U+00E9`, `CR+LF`, `EOF`.
pub(super) fn char_code_short(doc: &myedit_core::Document, off: u64) -> String {
    let len = doc.byte_len();
    if off >= len {
        return "EOF".into();
    }
    let b = doc.bytes(off..(off + 4).min(len));
    match (b[0], b.get(1)) {
        (b'\r', Some(b'\n')) => "CR+LF".into(),
        (b'\r', _) => "CR".into(),
        (b'\n', _) => "LF".into(),
        _ => match b
            .utf8_chunks()
            .next()
            .and_then(|c| c.valid().chars().next())
        {
            Some(c) => format!("U+{:04X}", c as u32),
            None => format!("0x{:02X}", b[0]),
        },
    }
}

/// Status message for "Código del carácter bajo el cursor".
pub(super) fn char_code_text(doc: &myedit_core::Document, off: u64) -> String {
    let len = doc.byte_len();
    if off >= len {
        return "Fin del archivo".into();
    }
    let b = doc.bytes(off..(off + 4).min(len));
    match (b[0], b.get(1)) {
        (b'\r', Some(b'\n')) => return "Fin de línea CR+LF (U+000D U+000A)".into(),
        (b'\r', _) => return "Fin de línea CR (U+000D)".into(),
        (b'\n', _) => return "Fin de línea LF (U+000A)".into(),
        _ => {}
    }
    let chunk = b.utf8_chunks().next();
    match chunk.and_then(|c| c.valid().chars().next()) {
        Some(c) => {
            let mut buf = [0u8; 4];
            let utf8: Vec<String> = c
                .encode_utf8(&mut buf)
                .bytes()
                .map(|x| format!("{x:02X}"))
                .collect();
            let shown = if c.is_control() {
                String::new()
            } else {
                format!("«{c}» ")
            };
            format!(
                "Carácter {shown}U+{:04X} (decimal {}) · UTF-8: {} · posición {off}",
                c as u32,
                c as u32,
                utf8.join(" ")
            )
        }
        None => format!("Byte no válido 0x{:02X} · posición {off}", b[0]),
    }
}

/// Submenu of Ver with the font commands.
const FONT_MENU: &str = "Fuente y representación";

impl MyEditApp {
    fn set_fallback_font(&mut self, ctx: &Context, p: Option<std::path::PathBuf>) {
        if let Some(Err(e)) = p.as_deref().map(display::check_font) {
            self.set_message(e);
            return;
        }
        self.settings.display.fallback_font = p;
        self.mark_settings(ctx.input(|i| i.time));
    }

    fn set_render(&mut self, ctx: &Context, f: impl FnOnce(&mut display::RenderSettings)) {
        f(&mut self.settings.display.render);
        self.mark_settings(ctx.input(|i| i.time));
    }

    /// Once per frame, before the shortcuts: applies the font and the tab
    /// width of the active document and shows this module's dialogs.
    pub(super) fn display_frame(&mut self, ctx: &Context) {
        let d = &self.settings.display;
        if let Some(f) = display::sync_font(ctx, &d.font, &d.fallback_font) {
            // A saved font that was read and is damaged is forgotten, so it
            // is not tried at every start. One that cannot be read now
            // (missing file, drive not connected) stays saved: the default
            // font is used for this session only.
            if f.font {
                self.settings.display.font = None;
            }
            if f.fallback {
                self.settings.display.fallback_font = None;
            }
            if f.font || f.fallback {
                self.mark_settings(ctx.input(|i| i.time));
            }
            self.set_message(crate::i18n::trf(
                "{} Se usa la fuente predeterminada.",
                &[&f.message],
            ));
        }
        display::sync_render(ctx, self.settings.display.render);
        self.sync_file_types();
        self.sync_languages();
        crate::text::set_tab_width(self.tab_indent(self.active).0);
        crate::text::set_wrap_indent(self.settings.display.wrap_indent);
        self.display_dialog(ctx);
    }

    /// Sets the highlighting language of tab `idx` (`None`: by extension).
    /// The tab's language (`tab.ws.language`, kept by sessions and shown
    /// in the status bar) drives the highlighter of every pane of the tab.
    pub(super) fn set_tab_language(&mut self, idx: usize, lang: Option<usize>) {
        let t = &mut self.tabs[idx];
        t.ws.language = lang.map(|i| LANGUAGES[i].id.to_string());
        self.ws.session_dirty = true;
        self.sync_languages();
    }

    /// Every editor's highlighter follows its tab's language choice.
    fn sync_languages(&mut self) {
        for t in &mut self.tabs {
            let want =
                t.ws.language
                    .as_deref()
                    .and_then(crate::highlight::language_index);
            if t.ed.display.hl.manual() != want {
                t.ed.display.hl.set_manual(want);
            }
            if let Some(s) = &mut t.view.split {
                if s.other.display.hl.manual() != want {
                    s.other.display.hl.set_manual(want);
                }
            }
        }
    }

    fn display_dialog(&mut self, ctx: &Context) {
        let Some(mut d) = ctx
            .data(|m| m.get_temp::<Option<DisplayDialog>>(dialog_id()))
            .flatten()
        else {
            return;
        };
        let mut open = true;
        let mut close = false;
        let now = ctx.input(|i| i.time);
        let (title, body): (&str, &str) = match &d {
            DisplayDialog::Guides { .. } => (
                "Guías de columna",
                "Columnas donde dibujar una guía vertical, separadas por comas (por ejemplo 80, 120):",
            ),
            DisplayDialog::WrapColumn { .. } => (
                "Columnas del ajuste",
                "Número de columnas al ajustar las líneas (10-1000):",
            ),
            DisplayDialog::Font { .. } => ("Fuente", "Fuente monoespaciada del texto:"),
            DisplayDialog::Page { .. } => (
                "Página",
                "Página para «Ajustar al ancho de la página»: las líneas se ajustan al ancho imprimible.",
            ),
            DisplayDialog::Colors { .. } => (
                "Colores del tema",
                "Colores del texto y de sus elementos (se guardan para el tema claro y el oscuro por separado):",
            ),
        };
        egui::Window::new(title)
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.label(body);
                match &mut d {
                    DisplayDialog::Guides { input, error } => {
                        let r = ui.text_edit_singleline(input);
                        r.request_focus();
                        if let Some(e) = error {
                            ui.colored_label(ui.visuals().error_fg_color, e.as_str());
                        }
                        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        ui.horizontal(|ui| {
                            if ui.button("Aceptar").clicked() || enter {
                                match parse_columns(input) {
                                    Ok(v) => {
                                        self.settings.display.column_guides_on = !v.is_empty();
                                        self.settings.display.column_guides = v;
                                        self.mark_settings(now);
                                        close = true;
                                    }
                                    Err(e) => *error = Some(e),
                                }
                            }
                            if ui.button("Cancelar").clicked() {
                                close = true;
                            }
                        });
                    }
                    DisplayDialog::WrapColumn { input, error } => {
                        let r = ui.text_edit_singleline(input);
                        r.request_focus();
                        if let Some(e) = error {
                            ui.colored_label(ui.visuals().error_fg_color, e.as_str());
                        }
                        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        ui.horizontal(|ui| {
                            if ui.button("Aceptar").clicked() || enter {
                                match input.trim().parse::<u32>() {
                                    Ok(n) if (10..=1000).contains(&n) => {
                                        let s = &mut self.settings;
                                        s.display.wrap_column = n;
                                        s.display.wrap_mode = WrapMode::Column;
                                        s.word_wrap = true;
                                        self.mark_settings(now);
                                        close = true;
                                    }
                                    _ => *error = Some("Escribe un número entre 10 y 1000".into()),
                                }
                            }
                            if ui.button("Cancelar").clicked() {
                                close = true;
                            }
                        });
                    }
                    DisplayDialog::Page { page } => {
                        egui::Grid::new("page-grid").num_columns(2).show(ui, |ui| {
                            ui.label("Papel:");
                            egui::ComboBox::from_id_salt("page-paper")
                                .selected_text(page.paper.name())
                                .show_ui(ui, |ui| {
                                    for p in Paper::ALL {
                                        ui.selectable_value(&mut page.paper, p, p.name());
                                    }
                                });
                            ui.end_row();
                            ui.label("Orientación:");
                            ui.horizontal(|ui| {
                                ui.radio_value(&mut page.landscape, false, "Vertical");
                                ui.radio_value(&mut page.landscape, true, "Horizontal");
                            });
                            ui.end_row();
                            ui.label("Márgenes (mm):");
                            ui.add(
                                egui::DragValue::new(&mut page.margin_mm)
                                    .range(0.0..=80.0)
                                    .speed(0.5),
                            );
                            ui.end_row();
                            ui.label("Fuente (pt):");
                            ui.add(
                                egui::DragValue::new(&mut page.font_pt)
                                    .range(4.0..=72.0)
                                    .speed(0.25),
                            );
                            ui.end_row();
                        });
                        ui.label(format!("Caracteres por línea: {}", page.columns()));
                        ui.horizontal(|ui| {
                            if ui.button("Aceptar").clicked() {
                                let s = &mut self.settings;
                                s.display.page = *page;
                                s.display.wrap_mode = WrapMode::Page;
                                s.word_wrap = true;
                                self.mark_settings(now);
                                close = true;
                            }
                            if ui.button("Cancelar").clicked() {
                                close = true;
                            }
                        });
                    }
                    DisplayDialog::Colors { dark } => {
                        ui.horizontal(|ui| {
                            ui.label("Tema:");
                            ui.radio_value(dark, false, "Claro");
                            ui.radio_value(dark, true, "Oscuro");
                        });
                        let vis = if *dark {
                            egui::Visuals::dark()
                        } else {
                            egui::Visuals::light()
                        };
                        let colors = theme_colors::ThemeColors::new(&self.settings.display.colors);
                        let mut edits: Vec<(String, Option<egui::Color32>)> = Vec::new();
                        egui::ScrollArea::vertical()
                            .max_height(360.0)
                            .show(ui, |ui| {
                                egui::Grid::new("theme-colors")
                                    .num_columns(3)
                                    .striped(true)
                                    .show(ui, |ui| {
                                        for (i, (_, name, elem)) in ELEMENTS.iter().enumerate() {
                                            let key = theme_colors::key(i, *dark);
                                            let custom =
                                                self.settings.display.colors.contains_key(&key);
                                            let mut c = colors.get(*elem, &vis);
                                            ui.label(if custom {
                                                RichText::new(*name).strong()
                                            } else {
                                                RichText::new(*name)
                                            });
                                            if ui.color_edit_button_srgba(&mut c).changed() {
                                                edits.push((key.clone(), Some(c)));
                                            }
                                            if ui
                                                .add_enabled(
                                                    custom,
                                                    egui::Button::new("Predeterminado"),
                                                )
                                                .clicked()
                                            {
                                                edits.push((key, None));
                                            }
                                            ui.end_row();
                                        }
                                    });
                            });
                        ui.horizontal(|ui| {
                            if ui.button("Restablecer este tema").clicked() {
                                let prefix = if *dark { "dark." } else { "light." };
                                let keys: Vec<String> = self
                                    .settings
                                    .display
                                    .colors
                                    .keys()
                                    .filter(|k| k.starts_with(prefix))
                                    .cloned()
                                    .collect();
                                edits.extend(keys.into_iter().map(|k| (k, None)));
                            }
                            if ui.button("Cerrar").clicked() {
                                close = true;
                            }
                        });
                        if !edits.is_empty() {
                            for (k, c) in edits {
                                match c {
                                    Some(c) => {
                                        self.settings
                                            .display
                                            .colors
                                            .insert(k, theme_colors::to_hex(c));
                                    }
                                    None => {
                                        self.settings.display.colors.remove(&k);
                                    }
                                }
                            }
                            self.mark_settings(now);
                        }
                    }
                    DisplayDialog::Font { fonts, error } => {
                        let cur = self.settings.display.font.clone();
                        let mut pick: Option<Option<std::path::PathBuf>> = None;
                        egui::ScrollArea::vertical()
                            .max_height(280.0)
                            .show(ui, |ui| {
                                if ui
                                    .radio(cur.is_none(), "Predeterminada (integrada)")
                                    .clicked()
                                {
                                    pick = Some(None);
                                }
                                for (name, path) in fonts.iter() {
                                    if ui
                                        .radio(
                                            cur.as_deref() == Some(path.as_path()),
                                            name.as_str(),
                                        )
                                        .on_hover_text(path.display().to_string())
                                        .clicked()
                                    {
                                        pick = Some(Some(path.clone()));
                                    }
                                }
                                if let Some(p) =
                                    cur.as_ref().filter(|p| !fonts.iter().any(|f| &f.1 == *p))
                                {
                                    let _ = ui.radio(true, display::font_name(p));
                                }
                            });
                        if fonts.is_empty() {
                            ui.label(
                                RichText::new(
                                    "No se encontraron fuentes monoespaciadas conocidas.",
                                )
                                .weak(),
                            );
                        }
                        if let Some(e) = error {
                            ui.colored_label(ui.visuals().error_fg_color, e.as_str());
                        }
                        ui.horizontal(|ui| {
                            if ui.button("Elegir archivo…").clicked() {
                                if let Some(p) = rfd::FileDialog::new()
                                    .set_title("Fuente monoespaciada")
                                    .add_filter("Fuentes", &["ttf", "otf", "ttc"])
                                    .pick_file()
                                {
                                    pick = Some(Some(p));
                                }
                            }
                            if ui.button("Cerrar").clicked() {
                                close = true;
                            }
                        });
                        ui.label(
                            RichText::new(
                                "El tamaño se cambia con el zoom (Ctrl+rueda, Ctrl++ / Ctrl+-).",
                            )
                            .small()
                            .weak(),
                        );
                        if let Some(p) = pick {
                            let fb = self.settings.display.fallback_font.clone();
                            match display::apply_fonts(ctx, p.as_deref(), fb.as_deref()) {
                                Ok(()) => {
                                    *error = None;
                                    ctx.data_mut(|m| {
                                        m.insert_temp(
                                            Id::unique("myedit-applied-font"),
                                            (p.clone(), fb.clone()),
                                        )
                                    });
                                    self.settings.display.font = p;
                                    self.mark_settings(now);
                                }
                                Err(e) => *error = Some(e.message),
                            }
                        }
                    }
                }
            });
        let keep = open && !close && !ctx.input(|i| i.key_pressed(egui::Key::Escape));
        ctx.data_mut(|m| m.insert_temp(dialog_id(), keep.then_some(d)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn char_codes_are_described() {
        let doc = myedit_core::Document::from_text("aé\r\n\u{1}\u{1F600}");
        assert!(char_code_text(&doc, 0).contains("U+0061"));
        let e = char_code_text(&doc, 1);
        assert!(e.contains("U+00E9") && e.contains("C3 A9"), "{e}");
        assert!(char_code_text(&doc, 3).contains("CR+LF"));
        assert!(char_code_text(&doc, 5).contains("U+0001"));
        assert!(char_code_text(&doc, 6).contains("U+1F600"));
        assert_eq!(char_code_text(&doc, 10), "Fin del archivo");
    }

    #[test]
    fn display_commands_are_registered() {
        let r = super::super::app_commands::build_registry();
        for id in [
            "view.wrap.none",
            "view.wrap.window",
            "view.wrap.column",
            "view.marks.eol",
            "view.line_numbers",
            "view.ruler",
            "view.indent_guides",
            "view.column_guides",
            "view.syntax",
            "view.syntax.auto",
            "view.syntax.rust",
            "view.syntax.csv",
            "view.tab.4",
            "view.tab.spaces",
            "view.font",
            "view.fullscreen",
            "view.char_code",
            "search.goto_bracket",
            "search.select_to_bracket",
            "view.wrap.page",
            "view.wrap.page_setup",
            "view.change_marks",
            "view.theme_colors",
            "window.sort_tabs.name",
            "window.sort_tabs.path",
            "window.sort_tabs.type",
        ] {
            assert!(r.get(id).is_some(), "{id}");
        }
    }
}
