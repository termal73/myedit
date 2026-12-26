//! Line tools of the app: filter bar ("Filtro"), bookmarks, word markers,
//! folding and narrowing commands, search extras (find the word at the
//! caret, count, search in the selection, highlight while typing, bookmark
//! every match) and the bookmark / marker lists.
//!
//! Child module of `app` (uses the app's internals). Commands are
//! registered from [`register`]; the per-frame work is
//! [`MyEditApp::lines_frame`].

use std::ops::Range;
use std::sync::Arc;

use eframe::egui::{self, Align, Button, Color32, Context, Layout, RichText, TextEdit, Ui};
use myedit_core::{Document, FindAll, LineScan};
use myedit_json::{sniff_csv, split_row, CsvDialect};

use super::app_commands::AppRegistry;
use super::{MyEditApp, Tab};
use crate::commands::{Command, Menu, Scope};
use crate::editor::multisel::MAX_CURSORS;
use crate::format;
use crate::linefilter::{Combine, Condition, ExtractJob, FilterJob, FilterSpec};
use crate::wordmarks::{self, WordMarkers};

/// Most matches "Reemplazar todo" handles inside a selection.
const MAX_SCOPED_REPLACE: usize = 1_000_000;
/// Biggest selection searched on the UI thread for scoped counts/replaces.
const MAX_SCOPE_SYNC: u64 = 256 << 20;
/// Bookmarked lines deleted / cut on the UI thread at most.
const MAX_BOOKMARK_EDIT: usize = 2_000_000;

/// Match colour of the incremental (as you type) highlight.
fn incremental_color(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgba_unmultiplied(80, 200, 255, 70)
    } else {
        Color32::from_rgba_unmultiplied(0, 150, 255, 60)
    }
}

/// State of the line tools (shared by all tabs).
pub struct LinesUi {
    pub filter_open: bool,
    focus_filter: bool,
    pub spec: FilterSpec,
    pub advanced: bool,
    pub bookmarks_open: bool,
    pub markers_open: bool,
    pub outline_open: bool,
    /// Outline rows `(header line, level)` for (tab, version).
    pub(super) outline: Option<(u64, u64, OutlineRows)>,
    pub markers: WordMarkers,
    /// Highlight the find bar's query while typing.
    pub incremental: bool,
    /// "Buscar solo en la selección": the scope, per tab.
    pub scope: Option<(u64, Range<u64>)>,
    pub(super) extract: Option<(ExtractJob, Option<String>)>,
    pub(super) count: Option<(u64, FindAll, Option<Range<u64>>)>,
    bookmark_all: Option<(u64, LineScan)>,
    /// "Buscar siguiente" through every tab.
    pub(super) tabs_find: Option<crate::find::TabsFindJob>,
    /// A "Buscar todas" in every tab is running: report the totals.
    pub(super) all_tabs_summary: bool,
    /// Line statistics: running job, result (tab id, version, stats).
    pub(super) stats_job: Option<crate::stats::StatsJob>,
    pub(super) stats: Option<(u64, u64, crate::stats::Stats)>,
    pub stats_open: bool,
    /// "Asistente de expresiones regulares".
    pub regex: crate::regex_ui::RegexTester,
    /// CSV dialect and column names of a tab (detected once).
    csv: Option<(u64, Option<CsvDialect>, Vec<String>)>,
}

impl Default for LinesUi {
    fn default() -> Self {
        LinesUi {
            filter_open: false,
            focus_filter: false,
            spec: FilterSpec {
                conds: vec![Condition::default()],
                ..FilterSpec::default()
            },
            advanced: false,
            bookmarks_open: false,
            markers_open: false,
            outline_open: false,
            outline: None,
            markers: WordMarkers::default(),
            incremental: true,
            scope: None,
            extract: None,
            count: None,
            bookmark_all: None,
            tabs_find: None,
            all_tabs_summary: false,
            stats_job: None,
            stats: None,
            stats_open: false,
            regex: Default::default(),
            csv: None,
        }
    }
}

fn caret_line(t: &Tab) -> Option<u64> {
    t.doc.line_of_offset(t.ed.caret())
}

/// The selection, or the word at the caret (single line, at most 256 B).
fn word_or_selection(t: &Tab) -> Option<String> {
    let sel = t.ed.selection();
    let r = if sel.is_empty() {
        crate::text::word_at(&t.doc, sel.start)
    } else {
        sel
    };
    if r.is_empty() || r.end - r.start > 256 {
        return None;
    }
    let s = t.doc.text(r).into_owned();
    (!s.contains(['\n', '\r'])).then_some(s)
}

fn active(a: &MyEditApp) -> &Tab {
    &a.tabs[a.active]
}

fn has_bookmarks(a: &MyEditApp) -> Result<(), &'static str> {
    if active(a).bookmarks.is_empty() {
        Err("No hay marcadores en este documento")
    } else {
        Ok(())
    }
}

fn has_filter(a: &MyEditApp) -> Result<(), &'static str> {
    if active(a).ed.lines.filter.is_some() {
        Ok(())
    } else {
        Err("No hay ningún filtro aplicado")
    }
}

fn cmd(
    id: &'static str,
    name: &'static str,
    m: Menu,
    run: fn(&mut MyEditApp, &Context),
) -> Command<MyEditApp> {
    Command::new(id, name, m, run)
}

const BOOKMARKS: &str = "Marcadores";
const WORDMARKS: &str = "Marcadores de palabras";
const FOLDING: &str = "Plegado y esquema";
const FOLD_LEVELS: [(&str, &str, u16); 8] = [
    ("fold.level1", "Plegar el nivel 1", 1),
    ("fold.level2", "Plegar el nivel 2", 2),
    ("fold.level3", "Plegar el nivel 3", 3),
    ("fold.level4", "Plegar el nivel 4", 4),
    ("fold.level5", "Plegar el nivel 5", 5),
    ("fold.level6", "Plegar el nivel 6", 6),
    ("fold.level7", "Plegar el nivel 7", 7),
    ("fold.level8", "Plegar el nivel 8", 8),
];

/// Every command of the line tools.
pub(super) fn register(r: &mut AppRegistry) {
    let b = Menu::Buscar;
    // --- Search extras (Buscar, groups 12-16) ---
    r.add(
        cmd(
            "search.find_word_next",
            "Buscar la palabra del cursor",
            b,
            |a, ctx| a.find_word(ctx, false),
        )
        .keys(&["Ctrl+F3"])
        .menu(12),
    );
    r.add(
        cmd(
            "search.find_word_prev",
            "Buscar la palabra del cursor hacia atrás",
            b,
            |a, ctx| a.find_word(ctx, true),
        )
        .keys(&["Ctrl+Shift+F3"])
        .menu(12),
    );
    r.add(
        cmd("search.count", "Contar coincidencias", b, |a, _| {
            a.count_matches()
        })
        .menu(14),
    );
    r.add(
        cmd(
            "search.in_selection",
            "Buscar solo en la selección",
            b,
            |a, _| a.toggle_scope(),
        )
        .checked(|a| a.lines.scope.as_ref().is_some_and(|s| s.0 == active(a).id))
        .menu(14),
    );
    r.add(
        cmd(
            "search.incremental",
            "Resaltar las coincidencias mientras escribes",
            b,
            |a, _| a.lines.incremental = !a.lines.incremental,
        )
        .checked(|a| a.lines.incremental)
        .menu(14),
    );
    r.add(
        cmd(
            "search.escapes",
            "Secuencias de escape en texto normal (\\n, \\t, \\xNN, \\uNNNN)",
            b,
            |a, _| a.search.escapes = !a.search.escapes,
        )
        .checked(|a| a.search.escapes)
        .menu(14),
    );
    r.add(
        cmd(
            "search.all_tabs",
            "Buscar en todas las pestañas abiertas",
            b,
            |a, _| a.search.all_tabs = !a.search.all_tabs,
        )
        .checked(|a| a.search.all_tabs)
        .menu(14),
    );
    r.add(
        cmd(
            "search.clear_highlight",
            "Borrar el resaltado de búsqueda",
            b,
            |a, _| {
                let t = &mut a.tabs[a.active];
                t.clear_matches();
                a.lines.incremental = false;
                a.set_message("Resaltado borrado");
            },
        )
        .menu(14),
    );
    r.add(
        cmd(
            "search.bookmark_all",
            "Marcar todas las líneas que coinciden",
            b,
            |a, _| a.bookmark_all_matches(),
        )
        .menu(14),
    );
    // --- Filter (Buscar, group 40) ---
    r.add(
        cmd("filter.open", "Filtro…", b, |a, _| a.open_filter(false))
            .keys(&["Ctrl+Shift+J"])
            .menu(40),
    );
    r.add(
        cmd(
            "filter.word",
            "Filtrar por la palabra del cursor",
            b,
            |a, _| a.open_filter(true),
        )
        .menu(40),
    );
    r.add(
        cmd("filter.clear", "Quitar el filtro", b, |a, _| {
            a.clear_filter()
        })
        .enabled(has_filter)
        .menu(40),
    );
    r.add(
        cmd(
            "filter.extract",
            "Extraer las líneas filtradas a un documento nuevo",
            b,
            |a, ctx| a.extract_filtered(ctx),
        )
        .enabled(has_filter)
        .menu(40),
    );
    // --- Bookmarks (Buscar › Marcadores, group 50) ---
    let bm = |c: Command<MyEditApp>| c.menu(50).submenu(BOOKMARKS);
    r.add(bm(cmd(
        "bookmark.toggle",
        "Poner o quitar marcador",
        b,
        |a, _| a.toggle_bookmark_at_caret(),
    )
    .keys(&["Ctrl+F2"])));
    r.add(bm(cmd("bookmark.next", "Marcador siguiente", b, |a, _| {
        a.step_bookmark(true)
    })
    .keys(&["F2"])
    .enabled(has_bookmarks)));
    r.add(bm(cmd("bookmark.prev", "Marcador anterior", b, |a, _| {
        a.step_bookmark(false)
    })
    .keys(&["Shift+F2"])
    .enabled(has_bookmarks)));
    r.add(bm(cmd(
        "bookmark.next_all_tabs",
        "Marcador siguiente (todas las pestañas)",
        b,
        |a, _| a.step_bookmark_all_tabs(true),
    )
    .keys(&["Alt+F2"])));
    r.add(bm(cmd(
        "bookmark.prev_all_tabs",
        "Marcador anterior (todas las pestañas)",
        b,
        |a, _| a.step_bookmark_all_tabs(false),
    )
    .keys(&["Alt+Shift+F2"])));
    r.add(bm(cmd(
        "bookmark.clear",
        "Quitar todos los marcadores",
        b,
        |a, _| {
            let n = a.tabs[a.active].bookmarks.clear();
            a.set_message(format!("{} marcadores quitados", format::num(n as u64)));
        },
    )
    .keys(&["Ctrl+Shift+F2"])
    .enabled(has_bookmarks)));
    r.add(bm(cmd(
        "bookmark.clear_all_tabs",
        "Quitar los marcadores de todas las pestañas",
        b,
        |a, _| {
            let n: usize = a.tabs.iter_mut().map(|t| t.bookmarks.clear()).sum();
            a.set_message(format!("{} marcadores quitados", format::num(n as u64)));
        },
    )));
    r.add(bm(cmd(
        "bookmark.invert",
        "Invertir marcadores",
        b,
        |a, _| {
            let t = &mut a.tabs[a.active];
            let total = t.doc.line_count().known;
            match t.bookmarks.invert(total) {
                Ok(()) => {
                    let n = t.bookmarks.len() as u64;
                    a.set_message(format!("{} líneas marcadas", format::num(n)));
                }
                Err(e) => a.set_message(e),
            }
        },
    )));
    r.add(bm(cmd(
        "bookmark.select",
        "Seleccionar las líneas marcadas",
        b,
        |a, _| a.select_bookmarked(),
    )
    .enabled(has_bookmarks)));
    r.add(bm(cmd(
        "bookmark.copy",
        "Copiar las líneas marcadas",
        b,
        |a, ctx| a.extract_bookmarked(ctx, true),
    )
    .enabled(has_bookmarks)));
    r.add(bm(cmd(
        "bookmark.cut",
        "Cortar las líneas marcadas",
        b,
        |a, ctx| a.cut_bookmarked(ctx),
    )
    .enabled(has_bookmarks)));
    r.add(bm(cmd(
        "bookmark.delete",
        "Eliminar las líneas marcadas",
        b,
        |a, _| a.delete_bookmarked(),
    )
    .enabled(has_bookmarks)));
    r.add(bm(cmd(
        "bookmark.extract",
        "Extraer las líneas marcadas a un documento nuevo",
        b,
        |a, ctx| a.extract_bookmarked(ctx, false),
    )
    .enabled(has_bookmarks)));
    // --- Word markers (Buscar › Marcadores de palabras, group 52) ---
    let wm = |c: Command<MyEditApp>| c.menu(52).submenu(WORDMARKS);
    r.add(wm(cmd(
        "wordmark.toggle",
        "Marcar o desmarcar la palabra del cursor",
        b,
        |a, _| {
            let Some(w) = word_or_selection(active(a)) else {
                a.set_message("Pon el cursor en una palabra o selecciona un texto corto");
                return;
            };
            let m = a.lines.markers.toggle(&w, true, false);
            a.set_message(m);
        },
    )
    .keys(&["F9"])));
    r.add(wm(cmd(
        "wordmark.clear",
        "Quitar todos los marcadores de palabras",
        b,
        |a, _| {
            let n = a.lines.markers.clear();
            a.set_message(format!("{n} marcadores de palabras quitados"));
        },
    )
    .keys(&["Shift+F9"])));
    // --- Folding and narrowing (Ver › Plegado y esquema, group 15) ---
    let v = Menu::Ver;
    let fold = |c: Command<MyEditApp>| c.menu(15).submenu(FOLDING);
    r.add(fold(
        cmd(
            "fold.toggle",
            "Plegar o desplegar el bloque",
            v,
            |a, ctx| {
                let t = &mut a.tabs[a.active];
                let m = t.ed.toggle_fold_at_caret(ctx, &mut t.doc);
                a.set_message(m);
            },
        )
        .keys(&["Ctrl+M"])
        .scope(Scope::Editor),
    ));
    r.add(fold(
        cmd(
            "fold.toggle_all",
            "Plegar todo o desplegar todo",
            v,
            |a, ctx| {
                let t = &mut a.tabs[a.active];
                let m = if t.ed.lines.folded_count() > 0 {
                    t.ed.unfold_all(&t.doc)
                } else {
                    t.ed.fold_all(ctx, &mut t.doc, None)
                };
                a.set_message(m);
            },
        )
        .keys(&["Ctrl+Shift+M"]),
    ));
    r.add(fold(cmd("fold.all", "Plegar todo", v, |a, ctx| {
        let t = &mut a.tabs[a.active];
        let m = t.ed.fold_all(ctx, &mut t.doc, None);
        a.set_message(m);
    })));
    r.add(fold(cmd("fold.unfold_all", "Desplegar todo", v, |a, _| {
        let t = &mut a.tabs[a.active];
        let m = t.ed.unfold_all(&t.doc);
        a.set_message(m);
    })));
    for (i, (id, name, _)) in FOLD_LEVELS.iter().enumerate() {
        fn run(a: &mut MyEditApp, ctx: &Context, i: usize) {
            let t = &mut a.tabs[a.active];
            let m = t.ed.fold_all(ctx, &mut t.doc, Some(FOLD_LEVELS[i].2));
            a.set_message(m);
        }
        r.add(
            Command::with_arg(id, name, v, run, i)
                .menu(16)
                .submenu(FOLDING),
        );
    }
    r.add(fold(
        cmd("fold.next_node", "Ir al bloque siguiente", v, |a, _| {
            let t = &mut a.tabs[a.active];
            let m = t.ed.goto_fold_node(&mut t.doc, true);
            a.set_message(m);
        })
        .keys(&["Alt+PageDown"]),
    ));
    r.add(fold(
        cmd("fold.prev_node", "Ir al bloque anterior", v, |a, _| {
            let t = &mut a.tabs[a.active];
            let m = t.ed.goto_fold_node(&mut t.doc, false);
            a.set_message(m);
        })
        .keys(&["Alt+PageUp"]),
    ));
    r.add(
        cmd("outline.move_up", "Mover el bloque arriba", v, |a, _| {
            let t = &mut a.tabs[a.active];
            let m = t.ed.move_outline_node(&mut t.doc, true);
            a.set_message(m);
        })
        .menu(18)
        .submenu(FOLDING),
    );
    r.add(
        cmd("outline.move_down", "Mover el bloque abajo", v, |a, _| {
            let t = &mut a.tabs[a.active];
            let m = t.ed.move_outline_node(&mut t.doc, false);
            a.set_message(m);
        })
        .menu(18)
        .submenu(FOLDING),
    );
    r.add(
        cmd(
            "view.narrow",
            "Estrechar: mostrar solo las líneas seleccionadas",
            v,
            |a, _| {
                let t = &mut a.tabs[a.active];
                let m = t.ed.narrow_to_selection(&mut t.doc);
                a.set_message(m);
            },
        )
        .menu(17)
        .submenu(FOLDING),
    );
    r.add(
        cmd("view.widen", "Ampliar: mostrar todo", v, |a, _| {
            let t = &mut a.tabs[a.active];
            let m = t.ed.widen(&mut t.doc);
            a.set_message(m);
        })
        .enabled(|a| {
            if active(a).doc.editable_range().is_some() {
                Ok(())
            } else {
                Err("No hay zona estrechada")
            }
        })
        .menu(17)
        .submenu(FOLDING),
    );
    // --- Tools: statistics and the regex assistant (Herramientas) ---
    let h = Menu::Herramientas;
    r.add(
        cmd(
            "tools.stats",
            "Estadísticas: cadenas frecuentes y líneas más largas…",
            h,
            |a, ctx| a.start_stats(ctx),
        )
        .menu(30),
    );
    r.add(
        cmd(
            "tools.regex",
            "Asistente de expresiones regulares…",
            h,
            |a, _| {
                a.lines.regex.open = true;
                if a.search.regex && !a.search.query.is_empty() {
                    a.lines.regex.pattern = a.search.query.clone();
                }
            },
        )
        .menu(30),
    );
    // --- Panels and overview (Ver, group 22) ---
    r.add(
        cmd("view.minimap", "Minimapa", v, |a, ctx| {
            a.settings.minimap = !a.settings.minimap;
            a.mark_settings(ctx.input(|i| i.time));
        })
        .checked(|a| a.settings.minimap)
        .menu(22),
    );
    r.add(
        cmd(
            "view.scroll_marks",
            "Marcas en la barra de desplazamiento",
            v,
            |a, ctx| {
                a.settings.scroll_marks = !a.settings.scroll_marks;
                a.mark_settings(ctx.input(|i| i.time));
            },
        )
        .checked(|a| a.settings.scroll_marks)
        .menu(22),
    );
    r.add(
        cmd("view.bookmarks_panel", "Lista de marcadores", v, |a, _| {
            a.lines.bookmarks_open = !a.lines.bookmarks_open
        })
        .checked(|a| a.lines.bookmarks_open)
        .menu(22),
    );
    r.add(
        cmd("view.outline_panel", "Esquema (bloques)", v, |a, _| {
            a.lines.outline_open = !a.lines.outline_open
        })
        .checked(|a| a.lines.outline_open)
        .menu(22),
    );
    r.add(
        cmd(
            "view.markers_panel",
            "Lista de marcadores de palabras",
            v,
            |a, _| a.lines.markers_open = !a.lines.markers_open,
        )
        .checked(|a| a.lines.markers_open)
        .menu(22),
    );
}

impl MyEditApp {
    // ------------------------------------------------------------------
    // Per frame
    // ------------------------------------------------------------------

    /// Bookmarks and change marks follow edits; highlights of the visible
    /// text; background jobs. Call before drawing the editor.
    pub(super) fn lines_frame(&mut self, ctx: &Context) {
        let mut restored = None;
        for t in &mut self.tabs {
            t.bookmarks.sync(&t.doc);
            // After "Recargar": bookmarks back on their text.
            if t.pending_bookmarks.is_some()
                && matches!(t.doc.load_state(), myedit_core::LoadState::Ready)
            {
                let saved = t.pending_bookmarks.take().unwrap_or_default();
                let rep = t.bookmarks.restore(&t.doc, &saved);
                if rep.moved + rep.lost > 0 {
                    restored = Some(rep);
                }
            }
        }
        if let Some(r) = restored {
            self.set_message(format!(
                "Marcadores tras recargar: {} en su sitio, {} movidos con su texto, {} perdidos",
                r.placed, r.moved, r.lost
            ));
        }
        let dark = ctx.global_style().visuals.dark_mode;
        let mut busy = false;
        // Highlights of the visible text.
        let incremental =
            (self.find_open && self.lines.incremental && !self.search.query.is_empty())
                .then(|| self.search.matcher().ok())
                .flatten();
        let tab = &mut self.tabs[self.active];
        let ranges = tab.ed.visible_byte_ranges(&tab.doc);
        let mut marks = Vec::new();
        for r in &ranges {
            if let Some(m) = &incremental {
                let text = tab.doc.bytes(r.clone());
                let col = incremental_color(dark);
                wordmarks::find_each(m, &text, r.start, 4000, |x| marks.push((x, col)));
            }
            marks.extend(
                self.lines
                    .markers
                    .highlights(&tab.doc, r.clone(), dark, 4000),
            );
        }
        marks.sort_by_key(|(r, _)| r.start);
        tab.marks = marks;
        // Find-all highlights of every visible line (the view may skip
        // hidden lines).
        tab.matches = match &tab.results {
            Some(res) if !res.stale && res.fa.doc_version() == tab.doc.version() => {
                let mut v = Vec::new();
                for r in &ranges {
                    v.extend(res.fa.ranges_in(
                        r.start.saturating_sub(1)..r.end.saturating_add(1),
                        crate::results::MAX_VISIBLE_HIGHLIGHTS,
                    ));
                }
                v.sort_by_key(|r| r.start);
                v.dedup();
                v
            }
            _ => Vec::new(),
        };
        if !self.lines.markers.is_empty() {
            busy |= self.lines.markers.update_counts(tab.id, &mut tab.doc);
        }
        // Count matches.
        if let Some((tid, fa, scope)) = &self.lines.count {
            if fa.is_finished() {
                let msg = if *tid != self.tabs[self.active].id {
                    None
                } else {
                    Some(match scope {
                        None => format!("{} coincidencias", format::num(fa.found())),
                        Some(s) if !fa.is_truncated() => {
                            let n = fa.index_at_or_after(s.end) - fa.index_at_or_after(s.start);
                            format!("{} coincidencias en la selección", format::num(n))
                        }
                        Some(_) => "Demasiadas coincidencias para contarlas en la selección".into(),
                    })
                };
                self.lines.count = None;
                if let Some(m) = msg {
                    self.set_message(m);
                }
            } else {
                busy = true;
            }
        }
        // Bookmark every matching line.
        if let Some((tid, scan)) = &self.lines.bookmark_all {
            let tid = *tid;
            let done = scan.is_finished();
            let chunks = scan.take();
            if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tid) {
                let mut lines = Vec::new();
                for c in &chunks {
                    for (w, &word) in c.bits.iter().enumerate() {
                        let mut x = word;
                        while x != 0 {
                            lines.push(c.first + w as u64 * 64 + u64::from(x.trailing_zeros()));
                            x &= x - 1;
                        }
                    }
                }
                if !lines.is_empty() {
                    t.bookmarks.add_many(lines);
                }
            }
            if done {
                let (_, matched) = scan.published();
                self.lines.bookmark_all = None;
                self.set_message(format!("{} líneas marcadas", format::num(matched)));
            } else {
                busy = true;
            }
        }
        // Find next through every tab.
        if let Some(job) = &self.lines.tabs_find {
            if let Some((res, wrapped)) = job.poll() {
                self.lines.tabs_find = None;
                // Narrowed meanwhile: a match outside is not offered. Only
                // the narrowing counts (finding is not editing: a read-only
                // tab is searched like any other).
                let found = res
                    .and_then(|(id, r)| Some((self.tab_index(id)?, r)))
                    .filter(|(i, r)| {
                        let t = &self.tabs[*i];
                        t.ed.check_narrowed(&t.doc, r).is_ok()
                    });
                match found {
                    Some((i, r)) => {
                        let switched = i != self.active;
                        self.active = i;
                        let t = &mut self.tabs[i];
                        let r = super::snap_to_chars(&t.doc, r);
                        t.ed.select(&mut t.doc, r);
                        self.focus_editor = true;
                        self.find_status = if wrapped {
                            Some(("Se ha dado la vuelta a todas las pestañas".into(), false))
                        } else if switched {
                            let title = self.tabs[i].title();
                            Some((format!("Encontrado en «{title}»"), false))
                        } else {
                            None
                        };
                    }
                    None => {
                        self.find_status =
                            Some(("No se ha encontrado en ninguna pestaña".into(), true))
                    }
                }
            } else {
                busy = true;
            }
        }
        // Totals of a "Buscar todas" in every tab.
        if self.lines.all_tabs_summary {
            let running = self
                .tabs
                .iter()
                .any(|t| t.results.as_ref().is_some_and(|r| !r.fa.is_finished()));
            if running {
                busy = true;
            } else {
                self.lines.all_tabs_summary = false;
                let counts: Vec<u64> = self
                    .tabs
                    .iter()
                    .map(|t| t.results.as_ref().map_or(0, |r| r.fa.found()))
                    .collect();
                let total: u64 = counts.iter().sum();
                let with = counts.iter().filter(|&&c| c > 0).count();
                self.find_status = Some((
                    format!(
                        "{} coincidencias en {with} de {} pestañas (F8 recorre todas)",
                        format::num(total),
                        self.tabs.len()
                    ),
                    total == 0,
                ));
            }
        }
        // Extraction to a new document or to the clipboard.
        if let Some((job, _)) = &self.lines.extract {
            if let Some(res) = job.poll() {
                let (job, then) = self.lines.extract.take().expect("checked");
                match res {
                    None => self.set_message("Extracción cancelada"),
                    Some(bytes) => self.finish_extract(ctx, &job, bytes, then),
                }
            } else {
                busy = true;
            }
        }
        if busy {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
    }

    fn finish_extract(
        &mut self,
        ctx: &Context,
        job: &ExtractJob,
        bytes: Vec<u8>,
        then: Option<String>,
    ) {
        let n = bytes.len() as u64;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        drop(bytes);
        if job.to_clipboard {
            ctx.copy_text(text);
            let mut msg = format!("Copiadas las {} ({})", job.what, format::size(n));
            if then.as_deref() == Some("cut") {
                msg = match self.delete_bookmarked_lines() {
                    Ok(k) => format!(
                        "Cortadas {} líneas marcadas ({})",
                        format::num(k as u64),
                        format::size(n)
                    ),
                    Err(e) => e,
                };
            }
            self.set_message(msg);
        } else {
            self.new_tab();
            let t = &mut self.tabs[self.active];
            t.doc.replace_with(Document::from_text(&text));
            t.ed = crate::editor::Editor::default();
            self.set_message(format!("Extraídas las {} ({})", job.what, format::size(n)));
        }
    }

    // ------------------------------------------------------------------
    // Search extras
    // ------------------------------------------------------------------

    /// Ctrl+F3: searches the word at the caret (or the selection).
    fn find_word(&mut self, ctx: &Context, backwards: bool) {
        let Some(w) = word_or_selection(active(self)) else {
            self.set_message("Pon el cursor en una palabra");
            return;
        };
        let t = active(self);
        let whole = t.ed.selection().is_empty();
        self.search.query = w;
        self.search.regex = false;
        self.search.whole_word = whole;
        // Search from the word itself so it is not found first.
        let tab = &mut self.tabs[self.active];
        if whole {
            let r = crate::text::word_at(&tab.doc, tab.ed.caret());
            tab.ed.select(&mut tab.doc, r);
        }
        self.find(ctx, backwards);
    }

    /// Find next / previous through every open tab (background).
    pub(super) fn find_in_all_tabs(
        &mut self,
        ctx: &Context,
        m: myedit_core::Matcher,
        backwards: bool,
    ) {
        if self.lines.tabs_find.is_some() {
            return;
        }
        let n = self.tabs.len();
        let cur = self.active;
        let sel = self.tabs[cur].ed.selection();
        let from = if backwards { sel.start } else { sel.end };
        let mut snaps = Vec::with_capacity(n);
        for k in 0..n {
            let t = &mut self.tabs[(cur + k) % n];
            // Narrowed tabs are searched only inside their narrowed region.
            let scope = t.ed.narrowed_bytes(&t.doc);
            snaps.push((t.id, t.doc.snapshot(), scope));
        }
        self.lines.tabs_find = Some(crate::find::TabsFindJob::spawn(
            ctx, snaps, m, from, backwards,
        ));
        self.find_status = Some(("Buscando en todas las pestañas…".into(), false));
    }

    /// F8 / Shift+F8 with "todas las pestañas": past the last result of
    /// this tab, the first result of the next tab with results. False to
    /// step inside the tab as usual.
    pub(super) fn step_result_across_tabs(&mut self, forward: bool) -> bool {
        let n = self.tabs.len();
        let t = &self.tabs[self.active];
        let caret = t.ed.caret();
        let wraps = t
            .results
            .as_ref()
            .is_none_or(|r| r.would_wrap(caret, forward));
        if n < 2 || !wraps {
            return false;
        }
        for k in 1..n {
            let i = if forward {
                (self.active + k) % n
            } else {
                (self.active + n - k) % n
            };
            let t = &mut self.tabs[i];
            let Some(r) = t.results.as_mut().and_then(|r| r.select_edge(!forward)) else {
                continue;
            };
            let r = super::snap_to_chars(&t.doc, r);
            t.ed.select(&mut t.doc, r);
            self.active = i;
            self.results_open = true;
            self.focus_editor = true;
            let title = self.tabs[i].title();
            self.set_message(format!("Resultados de «{title}»"));
            return true;
        }
        false
    }

    fn start_stats(&mut self, ctx: &Context) {
        self.lines.stats_open = true;
        if let Some(j) = &self.lines.stats_job {
            j.cancel();
        }
        let t = &mut self.tabs[self.active];
        self.lines.stats_job = Some(crate::stats::StatsJob::spawn(ctx, t.id, t.doc.snapshot()));
        self.lines.stats = None;
    }

    /// The statistics window (and its background job).
    pub(super) fn stats_window(&mut self, ctx: &Context) {
        if let Some(job) = &self.lines.stats_job {
            if let Some(res) = job.poll() {
                let (tab, version) = (job.tab, job.version);
                self.lines.stats_job = None;
                match res {
                    Some(s) => self.lines.stats = Some((tab, version, s)),
                    None => self.set_message("Estadísticas canceladas"),
                }
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
            }
        }
        if !self.lines.stats_open {
            return;
        }
        let mut open = true;
        let mut goto = None;
        let mut cancel = false;
        let mut again = false;
        let tab_id = active(self).id;
        egui::Window::new(crate::i18n::tr("Estadísticas del documento"))
            .open(&mut open)
            .default_width(560.0)
            .default_height(480.0)
            .resizable(true)
            .show(ctx, |ui| {
                if let Some(job) = &self.lines.stats_job {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new());
                        ui.label(format!("Analizando… {:.0} %", job.progress() * 100.0));
                        cancel = ui.small_button("Cancelar").clicked();
                    });
                    return;
                }
                let Some((tab, _, s)) = &self.lines.stats else {
                    ui.label("Sin datos.");
                    return;
                };
                if *tab != tab_id {
                    ui.label(RichText::new("Estas estadísticas son de otra pestaña.").weak());
                }
                ui.horizontal(|ui| {
                    ui.label(format!(
                        "{} líneas, {} vacías",
                        format::num(s.lines),
                        format::num(s.empty_lines)
                    ));
                    again = ui.small_button("Volver a calcular").clicked();
                });
                let row = |ui: &mut Ui, a: String, b: String| {
                    ui.label(RichText::new(a).monospace());
                    ui.add(egui::Label::new(RichText::new(b).monospace()).truncate());
                    ui.end_row();
                };
                egui::ScrollArea::vertical()
                    .id_salt("stats-scroll")
                    .show(ui, |ui| {
                        egui::CollapsingHeader::new("Líneas más largas")
                            .default_open(true)
                            .show(ui, |ui| {
                                egui::Grid::new("stats-long").striped(true).show(ui, |ui| {
                                    for &(l, n) in s.longest.iter().take(20) {
                                        if ui
                                            .link(format!("línea {}", format::num(l + 1)))
                                            .clicked()
                                        {
                                            goto = Some(l);
                                        }
                                        ui.label(format!("{} caracteres", format::num(n)));
                                        ui.end_row();
                                    }
                                });
                            });
                        egui::CollapsingHeader::new("Líneas más cortas (no vacías)").show(
                            ui,
                            |ui| {
                                egui::Grid::new("stats-short").striped(true).show(ui, |ui| {
                                    for &(l, n) in s.shortest.iter().take(20) {
                                        if ui
                                            .link(format!("línea {}", format::num(l + 1)))
                                            .clicked()
                                        {
                                            goto = Some(l);
                                        }
                                        ui.label(format!("{} caracteres", format::num(n)));
                                        ui.end_row();
                                    }
                                });
                            },
                        );
                        let approx = |f: u64| {
                            if f > 0 {
                                format!(" (aproximado: hasta {} menos)", format::num(f))
                            } else {
                                String::new()
                            }
                        };
                        egui::CollapsingHeader::new(format!(
                            "Líneas más repetidas{}",
                            approx(s.lines_floor)
                        ))
                        .default_open(true)
                        .show(ui, |ui| {
                            egui::Grid::new("stats-lines").striped(true).show(ui, |ui| {
                                for (t, c) in &s.top_lines {
                                    row(ui, format::num(*c), t.clone());
                                }
                            });
                        });
                        egui::CollapsingHeader::new(format!(
                            "Palabras más frecuentes{}",
                            approx(s.words_floor)
                        ))
                        .show(ui, |ui| {
                            egui::Grid::new("stats-words").striped(true).show(ui, |ui| {
                                for (t, c) in &s.top_words {
                                    row(ui, format::num(*c), t.clone());
                                }
                            });
                        });
                    });
            });
        if cancel {
            if let Some(j) = &self.lines.stats_job {
                j.cancel();
            }
        }
        if again {
            self.start_stats(ctx);
        }
        if let Some(l) = goto {
            self.goto_line_start(l);
        }
        self.lines.stats_open = open;
    }

    /// The regex assistant window.
    pub(super) fn regex_window(&mut self, ctx: &Context) {
        if let Some(crate::regex_ui::RegexAction::UseInFind {
            pattern,
            match_case,
        }) = self.lines.regex.show(ctx)
        {
            self.search.query = pattern;
            self.search.regex = true;
            self.search.match_case = match_case;
            self.search.escapes = false;
            self.open_find(false);
            self.focus_find = true;
            self.set_message("Expresión puesta en la barra de búsqueda");
        }
    }

    fn toggle_scope(&mut self) {
        let t = active(self);
        if self.lines.scope.as_ref().is_some_and(|s| s.0 == t.id) {
            self.lines.scope = None;
            self.set_message("Se busca en todo el documento");
            return;
        }
        let sel = t.ed.selection();
        if sel.is_empty() {
            self.set_message("Selecciona primero el texto en el que buscar");
            return;
        }
        let id = t.id;
        self.lines.scope = Some((id, sel.clone()));
        self.set_message(format!(
            "Se busca solo en la selección ({})",
            format::size(sel.end - sel.start)
        ));
    }

    /// The search scope of the active tab: the selection scope, else the
    /// narrowed lines; both: their intersection (empty when they do not
    /// meet), so a scoped search never reaches hidden lines.
    pub(super) fn search_scope(&self) -> Option<Range<u64>> {
        let t = active(self);
        let len = t.doc.byte_len();
        let sel = self
            .lines
            .scope
            .as_ref()
            .filter(|s| s.0 == t.id)
            .map(|s| s.1.start.min(len)..s.1.end.min(len));
        let narrow = t.ed.narrowed_bytes(&t.doc);
        intersect_scope(sel, narrow)
    }

    fn count_matches(&mut self) {
        let m = match self.search.matcher() {
            Ok(m) => m,
            Err(e) => {
                if !self.find_open {
                    self.open_find(false);
                }
                self.set_message(e);
                return;
            }
        };
        let scope = self.search_scope();
        let tab = &mut self.tabs[self.active];
        let cap = if scope.is_some() {
            Some(crate::panel_settings::find_all_cap())
        } else {
            Some(0)
        };
        let fa = tab.doc.find_all(&m, cap);
        self.lines.count = Some((tab.id, fa, scope));
        self.set_message("Contando coincidencias…");
    }

    fn bookmark_all_matches(&mut self) {
        let m = match self.search.matcher() {
            Ok(m) => m,
            Err(e) => {
                self.open_find(false);
                self.set_message(e);
                return;
            }
        };
        let tab = &mut self.tabs[self.active];
        let snap = tab.doc.snapshot();
        let scan = snap.classify_lines(move |l| m.find_in(l, 0).is_some());
        self.lines.bookmark_all = Some((tab.id, scan));
        self.set_message("Marcando las líneas que coinciden…");
    }

    /// "Reemplazar todo" inside the selection scope (or narrowed lines):
    /// on the UI thread, one undo step. Returns false to fall back to the
    /// whole-document replace.
    pub(super) fn replace_in_scope(&mut self) -> bool {
        let Some(scope) = self.search_scope() else {
            return false;
        };
        let m = match self.search.matcher() {
            Ok(m) => m,
            Err(e) => {
                self.find_status = Some((e, true));
                return true;
            }
        };
        if scope.end - scope.start > MAX_SCOPE_SYNC {
            self.find_status = Some((
                "La selección es demasiado grande para reemplazar en ella".into(),
                true,
            ));
            return true;
        }
        let rep = match self.search.replacement_text() {
            Ok(r) => r,
            Err(e) => {
                self.find_status = Some((e, true));
                return true;
            }
        };
        let regex = self.search.expands();
        let tab = &mut self.tabs[self.active];
        if let Err(r) = tab.check_edit_range(false, &scope) {
            self.find_status = Some((r.into(), true));
            return true;
        }
        let edits = scoped_edits(&tab.doc, &m, scope.clone(), &rep, regex);
        if edits.is_empty() {
            self.find_status = Some(("No se ha encontrado en la selección".into(), true));
            return true;
        }
        let n = edits.len();
        let delta: i64 = edits
            .iter()
            .map(|(r, t)| t.len() as i64 - (r.end - r.start) as i64)
            .sum();
        match tab.doc.apply_edits(&edits) {
            Ok(()) => {
                tab.clear_matches();
                let id = tab.id;
                let end = (scope.end as i64 + delta).max(scope.start as i64) as u64;
                if let Some(s) = &mut self.lines.scope {
                    if s.0 == id {
                        s.1 = scope.start..end;
                    }
                }
                self.find_status = Some((
                    format!("{} reemplazos en la selección", format::num(n as u64)),
                    false,
                ));
            }
            Err(e) => self.find_status = Some((crate::editor::edit_error_text(e), true)),
        }
        true
    }

    /// Extra controls of the find bar.
    pub(super) fn find_bar_extras(&mut self, ui: &mut Ui) {
        let id = active(self).id;
        let mut scoped = self.lines.scope.as_ref().is_some_and(|s| s.0 == id);
        if ui
            .toggle_value(&mut scoped, "Sel.")
            .on_hover_text("Buscar solo en la selección")
            .clicked()
        {
            self.lines.scope = None;
            if scoped {
                self.toggle_scope();
            }
        }
        ui.toggle_value(&mut self.search.escapes, "\\n")
            .on_hover_text("Secuencias de escape en texto normal: \\n \\t \\xNN \\uNNNN \\\\");
        ui.toggle_value(&mut self.search.all_tabs, "Pestañas")
            .on_hover_text(
                "Buscar en todas las pestañas abiertas (siguiente, anterior y Buscar todas)",
            );
        ui.toggle_value(&mut self.lines.incremental, "≈")
            .on_hover_text("Resaltar las coincidencias visibles mientras escribes");
        if ui
            .button("Contar")
            .on_hover_text("Contar coincidencias")
            .clicked()
        {
            self.count_matches();
        }
        if ui
            .button("Marcar")
            .on_hover_text("Poner un marcador en cada línea que coincide")
            .clicked()
        {
            self.bookmark_all_matches();
        }
    }

    // ------------------------------------------------------------------
    // Filter
    // ------------------------------------------------------------------

    fn open_filter(&mut self, word: bool) {
        self.lines.filter_open = true;
        self.lines.focus_filter = true;
        let w = word_or_selection(active(self));
        if let Some(w) = w {
            let c = &mut self.lines.spec.conds[0];
            if word || c.text.is_empty() {
                c.text = w;
                c.regex = false;
            }
            if word {
                self.apply_filter();
            }
        }
    }

    /// CSV mode (csv_ui.rs): pre-fills the filter bar with column `col`
    /// (and `text` when given); `open` also shows the bar and focuses it.
    pub(super) fn prefill_filter_column(&mut self, col: usize, text: Option<String>, open: bool) {
        if !open && !self.lines.filter_open {
            return;
        }
        let c = &mut self.lines.spec.conds[0];
        c.column = Some(col);
        if let Some(t) = text {
            c.text = t;
            c.regex = false;
        }
        if open {
            self.lines.filter_open = true;
            self.lines.focus_filter = true;
        }
    }

    /// CSV dialect and column names of the active tab (the CSV mode's
    /// dialect and names when the tab is in CSV mode).
    fn csv_info(&mut self) -> (Option<CsvDialect>, Vec<String>) {
        let t = active(self);
        if let Some(v) = &t.csv.view {
            let cols = (0..v.ncols.max(v.names.len())).map(|c| v.name(c)).collect();
            return (Some(v.dialect), cols);
        }
        if let Some((id, d, cols)) = &self.lines.csv {
            if *id == t.id {
                return (*d, cols.clone());
            }
        }
        let head = t
            .doc
            .bytes(0..t.doc.byte_len().min(myedit_json::SNIFF_BYTES));
        let d = sniff_csv(t.doc.path(), &head, t.doc.byte_len());
        let cols = match (d, t.doc.line(0)) {
            (Some(d), Some(l)) => {
                let fields = split_row(l.as_bytes(), &d);
                if d.header {
                    fields
                } else {
                    (1..=fields.len()).map(|i| format!("Columna {i}")).collect()
                }
            }
            _ => Vec::new(),
        };
        self.lines.csv = Some((t.id, d, cols.clone()));
        (d, cols)
    }

    pub(super) fn apply_filter(&mut self) {
        let (csv, _) = self.csv_info();
        let spec = self.lines.spec.clone();
        if spec.is_empty() {
            self.clear_filter();
            return;
        }
        let tab = &mut self.tabs[self.active];
        match FilterJob::start(&mut tab.doc, spec, csv) {
            Ok(job) => {
                let what = job.spec.describe();
                tab.ed.lines.set_filter(Some(job));
                tab.ed.lines.sync(&tab.doc);
                tab.ed.after_hiding(&tab.doc);
                self.set_message(format!("Filtrando: {what}"));
            }
            Err(e) => self.set_message(e),
        }
    }

    pub(super) fn clear_filter(&mut self) {
        let tab = &mut self.tabs[self.active];
        if tab.ed.lines.filter.is_some() {
            tab.ed.lines.set_filter(None);
            tab.ed.lines.sync(&tab.doc);
            tab.ed.after_hiding(&tab.doc);
            self.set_message("Filtro quitado");
        }
    }

    fn extract_filtered(&mut self, ctx: &Context) {
        let tab = &mut self.tabs[self.active];
        let Some(f) = &tab.ed.lines.filter else {
            self.set_message("No hay ningún filtro aplicado");
            return;
        };
        if !f.done {
            self.set_message("Espera a que termine el filtro para extraer las líneas");
            return;
        }
        // The projection holds filter, narrowing and folds; extract what
        // the filter shows (folds do not remove lines).
        let set = Arc::new(f.visible.clone());
        let snap = tab.doc.snapshot();
        let job = ExtractJob::spawn(ctx, snap, move |l| set.get(l), "líneas filtradas", false);
        self.lines.extract = Some((job, None));
        self.set_message("Extrayendo las líneas filtradas…");
    }

    /// The filter bar (bottom panel).
    pub(super) fn filter_bar(&mut self, ui: &mut Ui) {
        let (csv, cols) = self.csv_info();
        let mut apply = false;
        let mut clear = false;
        let mut extract = false;
        let mut close = false;
        let n_conds = self.lines.spec.conds.len();
        ui.horizontal(|ui| {
            ui.label(RichText::new("Filtro:").strong());
            let c = &mut self.lines.spec.conds[0];
            let r = ui.add(
                TextEdit::singleline(&mut c.text)
                    .id_salt("filter-text")
                    .desired_width(240.0)
                    .hint_text("Mostrar solo las líneas que contienen…"),
            );
            if self.lines.focus_filter {
                r.request_focus();
                self.lines.focus_filter = false;
            }
            if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                apply = true;
                r.request_focus();
            }
            if r.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                close = true;
            }
            ui.toggle_value(&mut c.match_case, "Aa")
                .on_hover_text("Coincidir mayúsculas y minúsculas");
            ui.toggle_value(&mut c.regex, ".*")
                .on_hover_text("Expresión regular");
            ui.toggle_value(&mut c.whole_word, "ab|")
                .on_hover_text("Solo palabras completas");
            if !cols.is_empty() && !self.lines.advanced {
                column_combo(ui, "filter-col-0", &mut c.column, &cols);
            }
            ui.toggle_value(&mut self.lines.spec.invert, "Invertir")
                .on_hover_text("Mostrar las líneas que NO cumplen el filtro");
            ui.label("Contexto:");
            ui.add(
                egui::DragValue::new(&mut self.lines.spec.before)
                    .range(0..=1000)
                    .prefix("antes "),
            );
            ui.add(
                egui::DragValue::new(&mut self.lines.spec.after)
                    .range(0..=1000)
                    .prefix("después "),
            );
            apply |= ui.button("Filtrar").on_hover_text("Intro").clicked();
            let has = active(self).ed.lines.filter.is_some();
            clear |= ui.add_enabled(has, Button::new("Quitar")).clicked();
            extract |= ui
                .add_enabled(has, Button::new("Extraer"))
                .on_hover_text("Copiar las líneas filtradas a un documento nuevo")
                .clicked();
            ui.toggle_value(&mut self.lines.advanced, "Avanzado")
                .on_hover_text("Varias condiciones (Y / O) y columnas CSV");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                close |= ui
                    .add(Button::new("×").frame(false))
                    .on_hover_text("Cerrar la barra (el filtro sigue aplicado)")
                    .clicked();
            });
        });
        if self.lines.advanced {
            let mut remove = None;
            for i in 1..n_conds {
                ui.horizontal(|ui| {
                    let c = &mut self.lines.spec.conds[i];
                    ui.label(match self.lines.spec.combine {
                        Combine::And => "  y",
                        Combine::Or => "  o",
                    });
                    ui.toggle_value(&mut c.negate, "No")
                        .on_hover_text("La línea NO debe contener el texto");
                    ui.add(
                        TextEdit::singleline(&mut c.text)
                            .id_salt(("filter-text", i))
                            .desired_width(220.0),
                    );
                    ui.toggle_value(&mut c.match_case, "Aa");
                    ui.toggle_value(&mut c.regex, ".*");
                    ui.toggle_value(&mut c.whole_word, "ab|");
                    if !cols.is_empty() {
                        column_combo(ui, &format!("filter-col-{i}"), &mut c.column, &cols);
                    }
                    if ui
                        .small_button("−")
                        .on_hover_text("Quitar la condición")
                        .clicked()
                    {
                        remove = Some(i);
                    }
                });
            }
            ui.horizontal(|ui| {
                if ui.small_button("+ Condición").clicked() && self.lines.spec.conds.len() < 16 {
                    self.lines.spec.conds.push(Condition::default());
                }
                ui.label("Combinar:");
                ui.radio_value(&mut self.lines.spec.combine, Combine::And, "Todas (Y)");
                ui.radio_value(&mut self.lines.spec.combine, Combine::Or, "Alguna (O)");
                let c0 = &mut self.lines.spec.conds[0];
                ui.toggle_value(&mut c0.negate, "No (1.ª)")
                    .on_hover_text("La primera condición: la línea NO debe contener el texto");
                if !cols.is_empty() {
                    ui.label("Primera condición en:");
                    column_combo(ui, "filter-col-0", &mut c0.column, &cols);
                }
                match csv {
                    Some(d) => {
                        ui.label(RichText::new(format!("CSV ({})", d.delimiter_name())).weak())
                    }
                    None => ui.label(RichText::new("Sin columnas (no es CSV)").weak()),
                };
            });
            if let Some(i) = remove {
                self.lines.spec.conds.remove(i);
            }
        }
        // Progress / summary of the applied filter.
        let t = &mut self.tabs[self.active];
        let lines = t.doc.line_count().known;
        if let Some(f) = &mut t.ed.lines.filter {
            let mut cancel = false;
            ui.horizontal(|ui| {
                let shown = f.visible.ones();
                if !f.done {
                    ui.add(egui::Spinner::new());
                    ui.label(format!(
                        "Filtrando {}: {} líneas encontradas ({:.0} %)",
                        f.spec.describe(),
                        format::num(f.matched()),
                        f.progress() * 100.0
                    ));
                    cancel = ui.small_button("Cancelar").clicked();
                } else {
                    ui.label(format!(
                        "Filtro {}: se muestran {} de {} líneas ({} coinciden)",
                        f.spec.describe(),
                        format::num(shown),
                        format::num(lines),
                        format::num(f.matched())
                    ));
                }
            });
            if cancel {
                f.cancel();
            }
        }
        if close {
            self.lines.filter_open = false;
            self.focus_editor = true;
        }
        if apply {
            self.apply_filter();
        }
        if clear {
            self.clear_filter();
        }
        if extract {
            self.extract_filtered(ui.ctx());
        }
    }

    // ------------------------------------------------------------------
    // Bookmarks
    // ------------------------------------------------------------------

    fn toggle_bookmark_at_caret(&mut self) {
        let t = &mut self.tabs[self.active];
        let Some(l) = caret_line(t) else {
            self.set_message("La línea aún no está indexada");
            return;
        };
        self.toggle_bookmark_line(l);
    }

    pub(super) fn toggle_bookmark_line(&mut self, l: u64) {
        let t = &mut self.tabs[self.active];
        let added = t.bookmarks.toggle(l);
        self.set_message(format!(
            "Marcador {} en la línea {}",
            if added { "puesto" } else { "quitado" },
            format::num(l + 1)
        ));
    }

    fn goto_line_start(&mut self, l: u64) {
        let t = &mut self.tabs[self.active];
        if let Some(off) = t.doc.offset_of_line(l) {
            t.ed.set_caret(&mut t.doc, off, false);
        }
        self.focus_editor = true;
    }

    /// Next / previous bookmark through every tab: after the last one of
    /// this tab, the first of the next tab with bookmarks.
    fn step_bookmark_all_tabs(&mut self, forward: bool) {
        let n = self.tabs.len();
        let t = active(self);
        let line = caret_line(t).unwrap_or(0);
        let here = if forward {
            t.bookmarks.after(line)
        } else {
            t.bookmarks.before(line)
        };
        let target = here.map(|l| (self.active, l)).or_else(|| {
            (1..=n).find_map(|k| {
                let i = if forward {
                    (self.active + k) % n
                } else {
                    (self.active + n - k) % n
                };
                let b = &self.tabs[i].bookmarks;
                let l = if forward {
                    b.lines().first()
                } else {
                    b.lines().last()
                };
                l.map(|&l| (i, l))
            })
        });
        match target {
            Some((i, l)) => {
                let switched = i != self.active;
                self.active = i;
                self.goto_line_start(l);
                let mut m = format!("Marcador en la línea {}", format::num(l + 1));
                if switched {
                    m += &format!(" de «{}»", self.tabs[i].title());
                }
                self.set_message(m);
            }
            None => self.set_message("No hay marcadores en ninguna pestaña"),
        }
    }

    fn step_bookmark(&mut self, forward: bool) {
        let t = active(self);
        let line = caret_line(t).unwrap_or(0);
        let res = if forward {
            t.bookmarks.next(line)
        } else {
            t.bookmarks.prev(line)
        };
        match res {
            Some((l, wrapped)) => {
                self.goto_line_start(l);
                let mut m = format!("Marcador en la línea {}", format::num(l + 1));
                if wrapped {
                    m += " (se ha dado la vuelta)";
                }
                self.set_message(m);
            }
            None => self.set_message("No hay marcadores en este documento"),
        }
    }

    fn select_bookmarked(&mut self) {
        let t = &mut self.tabs[self.active];
        let mut ranges = Vec::new();
        for &l in t.bookmarks.lines().iter().take(MAX_CURSORS) {
            if let Some(r) = t.doc.line_range(l) {
                ranges.push(r);
            }
        }
        if ranges.is_empty() {
            return;
        }
        let n = ranges.len();
        t.ed.set_selection_ranges(&mut t.doc, &ranges, 0);
        let mut m = format!("{} líneas marcadas seleccionadas", format::num(n as u64));
        if t.bookmarks.len() > MAX_CURSORS {
            m += &format!(" (máximo {})", format::num(MAX_CURSORS as u64));
        }
        self.set_message(m);
    }

    fn extract_bookmarked(&mut self, ctx: &Context, clipboard: bool) {
        self.spawn_bookmark_extract(ctx, clipboard, None);
    }

    fn spawn_bookmark_extract(&mut self, ctx: &Context, clipboard: bool, then: Option<String>) {
        if self.lines.extract.is_some() {
            self.set_message("Ya hay una extracción en curso");
            return;
        }
        let t = &mut self.tabs[self.active];
        let lines: Arc<Vec<u64>> = Arc::new(t.bookmarks.lines().to_vec());
        let snap = t.doc.snapshot();
        let job = ExtractJob::spawn(
            ctx,
            snap,
            move |l| lines.binary_search(&l).is_ok(),
            "líneas marcadas",
            clipboard,
        );
        self.lines.extract = Some((job, then));
    }

    fn cut_bookmarked(&mut self, ctx: &Context) {
        let t = active(self);
        if let Some(r) = t.ed.narrowed_lines(&t.doc) {
            if !t.bookmarks.lines().iter().all(|l| r.contains(l)) {
                self.set_message(crate::editor::NARROW_LOCKED);
                return;
            }
        }
        self.spawn_bookmark_extract(ctx, true, Some("cut".into()));
    }

    fn delete_bookmarked(&mut self) {
        match self.delete_bookmarked_lines() {
            Ok(n) => self.set_message(format!(
                "Eliminadas {} líneas marcadas (Ctrl+Z para deshacer)",
                format::num(n as u64)
            )),
            Err(e) => self.set_message(e),
        }
    }

    /// Deletes every bookmarked line (with its terminator), one undo step.
    fn delete_bookmarked_lines(&mut self) -> Result<usize, String> {
        let replacing = self.replace_job.is_some();
        let t = &mut self.tabs[self.active];
        if let Some(r) = t.lock_reason(replacing) {
            return Err(r.into());
        }
        let marks = t.bookmarks.lines();
        if marks.len() > MAX_BOOKMARK_EDIT {
            return Err(format!(
                "Demasiadas líneas marcadas para eliminarlas de una vez (máximo {})",
                format::num(MAX_BOOKMARK_EDIT as u64)
            ));
        }
        if let Some(n) = t.ed.narrowed_lines(&t.doc) {
            if !marks.iter().all(|l| n.contains(l)) {
                return Err(crate::editor::NARROW_LOCKED.into());
            }
        }
        let len = t.doc.byte_len();
        let mut ranges: Vec<Range<u64>> = Vec::with_capacity(marks.len());
        for &l in marks {
            let Some(s) = t.doc.offset_of_line(l) else {
                continue;
            };
            let e = t.doc.offset_of_line(l + 1).unwrap_or(len);
            match ranges.last_mut() {
                Some(last) if last.end == s => last.end = e,
                _ => ranges.push(s..e),
            }
        }
        // The last line has no terminator: take the one before it.
        if let Some(last) = ranges.last_mut() {
            if last.end == len && last.start > 0 && !t.doc.text(last.clone()).ends_with('\n') {
                let mut p = last.start - 1;
                if p > 0 && t.doc.text(p - 1..p) == "\r" {
                    p -= 1;
                }
                if ranges.len() < 2 || ranges[ranges.len() - 2].end <= p {
                    let l = ranges.last_mut().expect("non-empty");
                    l.start = p;
                }
            }
        }
        let n = marks.len();
        let edits: Vec<(Range<u64>, &str)> = ranges.into_iter().map(|r| (r, "")).collect();
        t.doc
            .apply_edits(&edits)
            .map_err(crate::editor::edit_error_text)?;
        t.clear_matches();
        t.ed.reset(&t.doc);
        Ok(n)
    }

    // ------------------------------------------------------------------
    // Side panel: bookmark list and word markers
    // ------------------------------------------------------------------

    pub(super) fn marks_panel(&mut self, ui: &mut Ui) {
        let mut goto = None;
        let dark = ui.visuals().dark_mode;
        if self.lines.bookmarks_open {
            let t = active(self);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Marcadores").strong());
                ui.label(RichText::new(format::num(t.bookmarks.len() as u64)).weak());
            });
            if t.bookmarks.is_empty() {
                ui.label(RichText::new("Ctrl+F2 pone un marcador en la línea del cursor.").weak());
            } else {
                let row_h = ui.text_style_height(&egui::TextStyle::Body) + 2.0;
                let lines = t.bookmarks.lines();
                egui::ScrollArea::vertical()
                    .id_salt("bookmark-list")
                    .max_height(
                        ui.available_height() * if self.lines.markers_open { 0.55 } else { 1.0 },
                    )
                    .show_rows(ui, row_h, lines.len(), |ui, range| {
                        for &l in &lines[range] {
                            let text = t.doc.line_slice(l, 0, 120).unwrap_or_default();
                            let label = format!("{:>8}  {}", format::num(l + 1), text.trim_end());
                            if ui
                                .add(
                                    egui::Label::new(RichText::new(label).monospace())
                                        .truncate()
                                        .sense(egui::Sense::click()),
                                )
                                .clicked()
                            {
                                goto = Some(l);
                            }
                        }
                    });
            }
            ui.separator();
        }
        if self.lines.markers_open {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Marcadores de palabras").strong());
                ui.label(
                    RichText::new(format!(
                        "{}/{}",
                        self.lines.markers.items.len(),
                        wordmarks::MAX_MARKERS
                    ))
                    .weak(),
                );
            });
            if self.lines.markers.is_empty() {
                ui.label(RichText::new("F9 marca la palabra del cursor con un color.").weak());
            }
            let mut remove = None;
            for (i, m) in self.lines.markers.items.iter().enumerate() {
                ui.horizontal(|ui| {
                    let (r, _) =
                        ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
                    ui.painter()
                        .rect_filled(r, 3.0, wordmarks::color(m.slot, dark));
                    ui.label(RichText::new(&m.text).monospace());
                    let count = match m.count() {
                        Some((n, true)) => format::num(n),
                        Some((n, false)) => format!("{}…", format::num(n)),
                        None => "…".into(),
                    };
                    ui.label(RichText::new(count).weak());
                    if ui
                        .small_button("×")
                        .on_hover_text("Quitar el marcador")
                        .clicked()
                    {
                        remove = Some(i);
                    }
                });
            }
            if let Some(i) = remove {
                self.lines.markers.remove(i);
            }
        }
        if self.lines.outline_open {
            if let Some(l) = self.outline_section(ui) {
                goto = Some(l);
            }
        }
        if let Some(l) = goto {
            self.goto_line_start(l);
        }
    }

    /// The outline: the code symbols of the tab when a language server or
    /// ctags provides them (code/mod.rs), else region headers up to level
    /// [`OUTLINE_LEVELS`], indented by level; a click goes there
    /// (unfolding if needed).
    fn outline_section(&mut self, ui: &mut Ui) -> Option<u64> {
        ui.separator();
        ui.horizontal(|ui| {
            ui.label(RichText::new("Esquema").strong());
            if ui
                .small_button("⏶")
                .on_hover_text("Mover el bloque del cursor arriba")
                .clicked()
            {
                let t = &mut self.tabs[self.active];
                let m = t.ed.move_outline_node(&mut t.doc, true);
                self.set_message(m);
            }
            if ui
                .small_button("⏷")
                .on_hover_text("Mover el bloque del cursor abajo")
                .clicked()
            {
                let t = &mut self.tabs[self.active];
                let m = t.ed.move_outline_node(&mut t.doc, false);
                self.set_message(m);
            }
        });
        if let Some(l) = self.symbol_outline(ui) {
            return l;
        }
        let ctx = ui.ctx().clone();
        let t = &mut self.tabs[self.active];
        let (id, version) = (t.id, t.doc.version());
        if !t.ed.lines.ensure_all_upto(&t.doc, OUTLINE_SYNC) {
            if let Some(p) = t.ed.fold_pass_progress() {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new());
                    ui.label(format!("Calculando… {:.0} %", p * 100.0));
                });
            } else if ui
                .button("Calcular el esquema")
                .on_hover_text("Recorre el documento en segundo plano")
                .clicked()
            {
                let m = t.ed.compute_outline(&ctx, &mut t.doc);
                self.set_message(m);
            }
            return None;
        }
        let fresh = self
            .lines
            .outline
            .as_ref()
            .is_some_and(|(i, v, _)| *i == id && *v == version);
        if !fresh {
            let rows =
                t.ed.lines
                    .all_regions(&t.doc)
                    .unwrap_or_default()
                    .iter()
                    .filter(|r| r.level <= OUTLINE_LEVELS)
                    .map(|r| (r.start, r.level))
                    .collect();
            self.lines.outline = Some((id, version, rows));
        }
        let rows = &self.lines.outline.as_ref().expect("set above").2;
        if rows.is_empty() {
            ui.label(RichText::new("No hay bloques en este documento.").weak());
            return None;
        }
        let t = &self.tabs[self.active];
        let mut goto = None;
        let row_h = ui.text_style_height(&egui::TextStyle::Body) + 2.0;
        egui::ScrollArea::vertical()
            .id_salt("outline-list")
            .show_rows(ui, row_h, rows.len(), |ui, range| {
                for &(l, level) in &rows[range] {
                    let text = t.doc.line_slice(l, 0, 160).unwrap_or_default();
                    let indent = "  ".repeat(usize::from(level.saturating_sub(1)));
                    let label = format!("{indent}{}", text.trim());
                    if ui
                        .add(
                            egui::Label::new(RichText::new(label).monospace())
                                .truncate()
                                .sense(egui::Sense::click()),
                        )
                        .on_hover_text(format!("Línea {}", format::num(l + 1)))
                        .clicked()
                    {
                        goto = Some(l);
                    }
                }
            });
        goto
    }
}

impl MyEditApp {
    /// The code symbols of the active tab as the outline (`None` when
    /// there are none: the region outline is shown instead). `Some(line)`
    /// = shown, with the line clicked if any.
    fn symbol_outline(&mut self, ui: &mut Ui) -> Option<Option<u64>> {
        let t = &self.tabs[self.active];
        let o = self.code.outline(t.id).filter(|o| !o.symbols.is_empty())?;
        let len = t.doc.byte_len();
        let source = if o.from_ctags {
            "ctags"
        } else {
            "servidor de lenguaje"
        };
        let stale = o.version != t.doc.version();
        ui.label(
            RichText::new(format!(
                "Símbolos ({source}){}",
                if stale { " · actualizando…" } else { "" }
            ))
            .small()
            .weak(),
        );
        let mut goto = None;
        let row_h = ui.text_style_height(&egui::TextStyle::Body) + 2.0;
        let syms = &o.symbols;
        egui::ScrollArea::vertical()
            .id_salt("outline-symbols")
            .show_rows(ui, row_h, syms.len(), |ui, range| {
                for s in &syms[range] {
                    let indent = "  ".repeat(s.depth as usize);
                    let label = format!("{indent}{}  ·  {}", s.name, s.kind);
                    let r = ui
                        .add(
                            egui::Label::new(RichText::new(label).monospace())
                                .truncate()
                                .sense(egui::Sense::click()),
                        )
                        .on_hover_text(s.detail.clone().unwrap_or_else(|| s.kind.to_string()));
                    if r.clicked() {
                        goto = t.doc.line_of_offset(s.selection.start.min(len));
                    }
                }
            });
        Some(goto)
    }
}

/// Outline rows: `(header line, level)`.
type OutlineRows = Vec<(u64, u16)>;

/// Levels listed in the outline panel.
const OUTLINE_LEVELS: u16 = 3;
/// Documents up to this size get their outline on the UI thread.
const OUTLINE_SYNC: u64 = 2 << 20;

fn column_combo(ui: &mut Ui, id: &str, col: &mut Option<usize>, cols: &[String]) {
    let label = match col {
        None => "Toda la línea".to_string(),
        Some(k) => cols
            .get(*k)
            .cloned()
            .unwrap_or_else(|| format!("Columna {}", *k + 1)),
    };
    egui::ComboBox::from_id_salt(id)
        .selected_text(label)
        .width(130.0)
        .show_ui(ui, |ui| {
            ui.selectable_value(col, None, "Toda la línea");
            for (k, name) in cols.iter().enumerate().take(myedit_json::MAX_COLUMNS) {
                ui.selectable_value(col, Some(k), format!("{}: {name}", k + 1));
            }
        });
}

/// Status bar text of the hidden lines of a tab and of running line jobs.
pub(super) fn status(ui: &mut Ui, t: &Tab, lines_ui: &LinesUi) {
    if let Some((job, _)) = &lines_ui.extract {
        ui.add(egui::Spinner::new());
        ui.label(format!(
            "Extrayendo {}… {:.0} %",
            job.what,
            job.progress() * 100.0
        ));
        if ui.small_button("Cancelar").clicked() {
            job.cancel();
        }
    }
    let lv = &t.ed.lines;
    if !lv.is_active() && lv.pass.is_none() {
        return;
    }
    let lines = t.doc.line_count().known;
    if let Some(p) = t.ed.fold_pass_progress() {
        ui.label(format!("Calculando bloques… {:.0} %", p * 100.0));
    }
    let hidden = lv.proj.hidden_lines(lines);
    if hidden > 0 {
        let what = match (
            lv.filter.is_some(),
            lv.narrow.is_some(),
            lv.folded_count() > 0,
        ) {
            (true, _, _) => "filtro",
            (_, true, _) => "estrechado",
            _ => "plegado",
        };
        ui.label(
            RichText::new(format!("{} líneas ocultas ({what})", format::num(hidden)))
                .color(ui.visuals().warn_fg_color),
        )
        .on_hover_text("Ver › Plegado y esquema · Buscar › Filtro");
    }
}

/// `sel` intersected with `narrow` (an empty range at the narrowed start
/// when they do not meet); either one alone when the other is `None`.
fn intersect_scope(sel: Option<Range<u64>>, narrow: Option<Range<u64>>) -> Option<Range<u64>> {
    match (sel, narrow) {
        (Some(s), Some(n)) => {
            let start = s.start.max(n.start);
            let end = s.end.min(n.end);
            Some(if start <= end {
                start..end
            } else {
                n.start..n.start
            })
        }
        (s, n) => s.or(n),
    }
}

/// The replacements of every match inside `scope` (at most
/// [`MAX_SCOPED_REPLACE`]). Reads only `scope`, in bounded windows: a
/// scope near the start of a huge file no longer scans to its end.
fn scoped_edits(
    doc: &myedit_core::Document,
    m: &myedit_core::Matcher,
    scope: Range<u64>,
    rep: &str,
    regex: bool,
) -> Vec<(Range<u64>, String)> {
    let mut edits: Vec<(Range<u64>, String)> = Vec::new();
    crate::find::scan_scope(
        |r| doc.bytes(r),
        m,
        scope.start,
        scope,
        |r| {
            let new = if regex {
                let text = doc.text(r.clone()).into_owned();
                crate::find::replacement_for(m, &text, rep, true).unwrap_or_else(|| rep.to_owned())
            } else {
                rep.to_owned()
            };
            edits.push((r, new));
            edits.len() < MAX_SCOPED_REPLACE
        },
    );
    edits
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A selection scope is cut to the narrowed lines (finding L2).
    #[test]
    fn selection_scope_intersects_narrowing() {
        assert_eq!(intersect_scope(Some(0..10), Some(4..8)), Some(4..8));
        assert_eq!(intersect_scope(Some(5..20), Some(4..8)), Some(5..8));
        assert_eq!(intersect_scope(Some(0..3), Some(4..8)), Some(4..4));
        assert_eq!(intersect_scope(Some(0..3), None), Some(0..3));
        assert_eq!(intersect_scope(None, Some(4..8)), Some(4..8));
        assert_eq!(intersect_scope(None, None), None);
    }

    /// "Reemplazar todo" in a scope only sees the scope (finding M2: the
    /// last search ran on to the end of the file).
    #[test]
    fn scoped_replace_stays_in_scope() {
        let doc = myedit_core::Document::from_text("a1 a2\na3 a4\na5");
        let m = myedit_core::SearchQuery::regex(r"a(\d)").compile().unwrap();
        let edits = scoped_edits(&doc, &m, 3..10, "b$1", true);
        assert_eq!(edits, vec![(3..5, "b2".to_string()), (6..8, "b3".into())]);
        let edits = scoped_edits(&doc, &m, 6..11, "x", false);
        assert_eq!(edits, vec![(6..8, "x".to_string()), (9..11, "x".into())]);
        assert!(scoped_edits(&doc, &m, 12..12, "x", false).is_empty());
    }
}
