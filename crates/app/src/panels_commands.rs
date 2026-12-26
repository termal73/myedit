//! Commands of the panels and web content features (child module of
//! `app`, implemented in `panels.rs`), registered from
//! `app_commands::build_registry`:
//!
//! * Archivo: menú Nuevo (Ctrl+Alt+N), nuevo y pegar como cita / Markdown /
//!   HTML, nuevo con codificación, seguir el final del archivo (Ctrl+F5).
//! * Editar › Markdown / HTML: negrita (Ctrl+B), cursiva, tachado, código,
//!   títulos, citas, listas, bloques de código, enlaces, imágenes, tablas,
//!   índice.
//! * Convertir › Markdown y HTML.
//! * Ver: vista previa (Alt+Shift+V), navegador integrado, documentos
//!   abiertos (sin atajo: Ctrl+Shift+E es el explorador), barra de notificaciones, desplazamiento suave.
//! * Buscar › Marcadores: olvidar los marcadores guardados.

use eframe::egui::{Context, Ui};

use super::app_commands::AppRegistry;
use super::panels::Side;
use super::ws_app::PasteMode;
use super::MyEditApp;
use crate::commands::{Command, Menu, Scope};
use crate::markup::{self, Inline};

fn cmd(
    id: &'static str,
    name: &'static str,
    category: Menu,
    run: fn(&mut MyEditApp, &Context),
) -> Command<MyEditApp> {
    Command::new(id, name, category, run)
}

fn editable(a: &MyEditApp) -> Result<(), &'static str> {
    let t = &a.tabs[a.active];
    let replacing = a.replace_job.as_ref().is_some_and(|j| j.tab == t.id);
    match t.lock_reason(replacing) {
        Some(r) => Err(r),
        None => Ok(()),
    }
}

fn has_path(a: &MyEditApp) -> Result<(), &'static str> {
    if a.tabs[a.active].doc.path().is_some() {
        Ok(())
    } else {
        Err("El documento no tiene archivo")
    }
}

const MARKUP_MENU: &str = "Markdown / HTML";
const CONVERT_MENU: &str = "Markdown y HTML";

pub(super) fn register(r: &mut AppRegistry) {
    register_file(r);
    register_markup(r);
    register_convert(r);
    register_view(r);
    r.add(
        cmd(
            "bookmark.forget_saved",
            "Olvidar los marcadores guardados de archivos cerrados",
            Menu::Buscar,
            |a, _| {
                a.panels.store.clear();
                a.set_message("Se han olvidado los marcadores guardados");
            },
        )
        .menu(50)
        .submenu("Marcadores"),
    );
}

fn register_file(r: &mut AppRegistry) {
    let m = Menu::Archivo;
    r.add(
        cmd("file.new_menu", "Menú Nuevo…", m, |a, ctx| {
            a.open_new_menu(ctx)
        })
        .keys(&["Ctrl+Alt+N"])
        .tooltip("Documento vacío, nuevo y pegar, con codificación o desde plantilla")
        .menu(10),
    );
    for (id, name, mode) in [
        (
            "file.new_paste_quoted",
            "Nuevo y pegar como cita",
            PasteMode::NewQuoted,
        ),
        (
            "file.new_paste_markdown",
            "Nuevo y pegar como Markdown",
            PasteMode::NewMarkdown,
        ),
        (
            "file.new_paste_html",
            "Nuevo y pegar como HTML",
            PasteMode::NewHtml,
        ),
    ] {
        fn run(a: &mut MyEditApp, ctx: &Context, i: usize) {
            let mode = [
                PasteMode::NewQuoted,
                PasteMode::NewMarkdown,
                PasteMode::NewHtml,
            ][i];
            a.request_paste(ctx, mode);
        }
        let i = match mode {
            PasteMode::NewQuoted => 0,
            PasteMode::NewMarkdown => 1,
            _ => 2,
        };
        r.add(Command::with_arg(id, name, m, run, i).menu(10));
    }
    r.add_widget(m, Some("Nuevo con codificación"), 10, draw_new_encoding);
    r.add(
        cmd(
            "file.follow",
            "Seguir el final del archivo",
            m,
            |a, _| a.toggle_follow(),
        )
        .keys(&["Ctrl+F5"])
        .enabled(has_path)
        .checked(|a| a.is_following())
        .tooltip("Muestra lo que otro programa añade al archivo (registros); avisa si se vacía, rota o se borra")
        .menu(20),
    );
}

fn draw_new_encoding(a: &mut MyEditApp, ui: &mut Ui) {
    let mut pick = None;
    for e in a.encoding_list() {
        if ui.button(e.name()).clicked() {
            pick = Some(e);
        }
    }
    if let Some(e) = pick {
        a.new_with_encoding(e);
    }
}

fn register_markup(r: &mut AppRegistry) {
    let m = Menu::Editar;
    let place = |c: Command<MyEditApp>| {
        c.scope(Scope::Editor)
            .enabled(editable)
            .menu(60)
            .submenu(MARKUP_MENU)
    };
    for (id, name, style, key) in [
        ("markup.bold", "Negrita", Inline::Bold, Some("Ctrl+B")),
        ("markup.italic", "Cursiva", Inline::Italic, None),
        ("markup.strike", "Tachado", Inline::Strike, None),
        ("markup.code", "Código en línea", Inline::Code, None),
    ] {
        fn run(a: &mut MyEditApp, _: &Context, i: usize) {
            let s = [Inline::Bold, Inline::Italic, Inline::Strike, Inline::Code][i];
            a.markup_inline(s);
        }
        let i = match style {
            Inline::Bold => 0,
            Inline::Italic => 1,
            Inline::Strike => 2,
            Inline::Code => 3,
        };
        let mut c = place(Command::with_arg(id, name, m, run, i));
        if let Some(k) = key {
            c = c.keys(&[k]);
        }
        r.add(c);
    }
    r.add(place(cmd(
        "markup.clear_formatting",
        "Quitar el formato",
        m,
        |a, _| {
            a.markup_edit(false, |t, _, k| match k {
                super::panels::Markup::Markdown => (markup::clear_formatting(t), None),
                super::panels::Markup::Html => (markup::html_clear_formatting(t), None),
            })
        },
    )));
    const HEADINGS: [(&str, &str); 7] = [
        ("markup.heading.0", "Párrafo (sin título)"),
        ("markup.heading.1", "Título 1"),
        ("markup.heading.2", "Título 2"),
        ("markup.heading.3", "Título 3"),
        ("markup.heading.4", "Título 4"),
        ("markup.heading.5", "Título 5"),
        ("markup.heading.6", "Título 6"),
    ];
    for (level, (id, name)) in HEADINGS.iter().enumerate() {
        fn run(a: &mut MyEditApp, _: &Context, level: usize) {
            a.markup_heading(level as u8);
        }
        r.add(place(Command::with_arg(id, name, m, run, level)));
    }
    r.add(place(cmd("markup.quote", "Cita", m, |a, _| {
        a.markup_edit(true, |t, nl, k| match k {
            super::panels::Markup::Markdown => (markup::toggle_quote(t), None),
            super::panels::Markup::Html => (markup::html_toggle_quote(t, nl), None),
        })
    })));
    r.add(place(cmd(
        "markup.bullets",
        "Lista con viñetas",
        m,
        |a, _| {
            a.markup_edit(true, |t, nl, k| match k {
                super::panels::Markup::Markdown => (markup::toggle_bullets(t), None),
                super::panels::Markup::Html => (markup::html_toggle_list(t, false, nl), None),
            })
        },
    )));
    r.add(place(cmd(
        "markup.numbering",
        "Lista numerada",
        m,
        |a, _| {
            a.markup_edit(true, |t, nl, k| match k {
                super::panels::Markup::Markdown => (markup::toggle_numbering(t), None),
                super::panels::Markup::Html => (markup::html_toggle_list(t, true, nl), None),
            })
        },
    )));
    r.add(place(cmd(
        "markup.code_block",
        "Bloque de código",
        m,
        |a, _| {
            a.markup_edit(true, |t, nl, k| match k {
                super::panels::Markup::Markdown => (markup::toggle_code_block(t, nl), None),
                super::panels::Markup::Html => (markup::html_toggle_code_block(t, nl), None),
            })
        },
    )));
    r.add(place(cmd("markup.link", "Enlace", m, |a, _| {
        a.markup_link(false)
    })));
    r.add(place(cmd("markup.image", "Imagen", m, |a, _| {
        a.markup_link(true)
    })));
    r.add(place(cmd(
        "markup.remove_links",
        "Quitar los enlaces",
        m,
        |a, _| {
            a.markup_edit(false, |t, _, k| match k {
                super::panels::Markup::Markdown => (markup::remove_links(t), None),
                super::panels::Markup::Html => (markup::html_remove_links(t), None),
            })
        },
    )));
    r.add(place(cmd("markup.table", "Insertar tabla", m, |a, _| {
        a.markup_table()
    })));
    r.add(place(cmd(
        "markup.format_table",
        "Alinear la tabla de Markdown",
        m,
        |a, _| a.markup_format_table(),
    )));
    r.add(place(cmd(
        "markup.toc",
        "Insertar índice de títulos",
        m,
        |a, _| a.markup_toc(),
    )));
}

fn register_convert(r: &mut AppRegistry) {
    let m = Menu::Convertir;
    let place = |c: Command<MyEditApp>| {
        c.scope(Scope::Editor)
            .enabled(editable)
            .tooltip("La selección o, sin selección, todo el documento")
            .menu(90)
            .submenu(CONVERT_MENU)
    };
    r.add(place(cmd(
        "convert.md_to_html",
        "Markdown a HTML",
        m,
        |a, _| a.markup_convert(markup::md_to_html, Some("html")),
    )));
    r.add(place(cmd(
        "convert.html_to_md",
        "HTML a Markdown",
        m,
        |a, _| a.markup_convert(markup::html_to_md, Some("markdown")),
    )));
    r.add(place(cmd(
        "convert.md_to_text",
        "Markdown a texto sin formato",
        m,
        |a, _| a.markup_convert(markup::md_to_text, Some("plain")),
    )));
    r.add(place(cmd(
        "convert.html_to_text",
        "HTML a texto sin formato",
        m,
        |a, _| a.markup_convert(markup::html_to_text, Some("plain")),
    )));
    r.add(
        cmd(
            "convert.md_to_html_page",
            "Markdown a página HTML (pestaña nueva)",
            m,
            |a, _| a.markup_html_page(),
        )
        .menu(90)
        .submenu(CONVERT_MENU),
    );
}

fn register_view(r: &mut AppRegistry) {
    let m = Menu::Ver;
    r.add(
        cmd(
            "view.preview",
            "Vista previa (Markdown / HTML)",
            m,
            |a, ctx| {
                let p = &mut a.settings.panels;
                if p.preview_open && a.panels.side == Side::Preview {
                    p.preview_open = false;
                } else {
                    p.preview_open = true;
                    a.panels.side = Side::Preview;
                }
                a.mark_settings(ctx.input(|i| i.time));
            },
        )
        .keys(&["Alt+Shift+V"])
        .checked(|a| a.settings.panels.preview_open && a.panels.side == Side::Preview)
        .menu(70),
    );
    r.add(
        cmd(
            "view.preview_sync",
            "Sincronizar el desplazamiento de la vista previa",
            m,
            |a, ctx| {
                a.settings.panels.preview_sync = !a.settings.panels.preview_sync;
                a.mark_settings(ctx.input(|i| i.time));
            },
        )
        .checked(|a| a.settings.panels.preview_sync)
        .menu(70),
    );
    r.add(
        cmd("view.web", "Navegador web integrado", m, |a, _| {
            a.open_web_panel()
        })
        .checked(|a| a.settings.panels.preview_open && a.panels.side == Side::Web)
        .menu(70),
    );
    r.add(
        cmd(
            "web.open_selection",
            "Abrir la dirección seleccionada en el navegador integrado",
            m,
            |a, ctx| match a.url_at_caret() {
                Some(u) => a.web_navigate(ctx, u, true),
                None => a.set_message("No hay ninguna dirección (http://, https://, file://) en la selección ni en la línea"),
            },
        )
        .menu(70),
    );
    r.add(
        cmd(
            "view.open_docs",
            "Panel de documentos abiertos",
            m,
            |a, ctx| {
                a.settings.panels.open_docs_open = !a.settings.panels.open_docs_open;
                a.mark_settings(ctx.input(|i| i.time));
            },
        )
        .checked(|a| a.settings.panels.open_docs_open)
        .menu(70),
    );
    r.add(
        cmd(
            "view.notifications",
            "Barra de notificaciones",
            m,
            |a, ctx| {
                let p = &mut a.settings.panels;
                p.notifications_open = !p.notifications_open;
                if !p.notifications_open {
                    for n in &mut a.panels.notes {
                        n.seen = true;
                    }
                }
                a.mark_settings(ctx.input(|i| i.time));
            },
        )
        .checked(|a| a.settings.panels.notifications_open)
        .tooltip(
            "Avisos de archivos borrados, seguidos y recargados; se abre sola con cada aviso nuevo",
        )
        .menu(70),
    );
    r.add(
        cmd("view.smooth_scroll", "Desplazamiento suave", m, |a, ctx| {
            a.settings.panels.smooth_scroll = !a.settings.panels.smooth_scroll;
            a.mark_settings(ctx.input(|i| i.time));
        })
        .checked(|a| a.settings.panels.smooth_scroll)
        .menu(70),
    );
}
