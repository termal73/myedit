//! Arrangement of the menu bar (0.8.0): the most used entries of each top
//! menu stay at its first level and the rest go to themed submenus, so no
//! menu level has more than [`MAX_ENTRIES`] entries and none falls off the
//! screen. The feature modules register their commands where they like;
//! this table, applied once after every command is registered, has the
//! last word on the submenu of each entry. Every entry keeps its menu (the
//! command palette, Ctrl+Shift+P, still lists every command), and a
//! command hidden in "Personalizar barras y menús" is hidden wherever this
//! table puts it.
//!
//! The menus are also drawn inside a scroll area capped to the window
//! height (`menu_scroll`), a safety net for long dynamic lists (recent
//! files, open tabs, languages).

use eframe::egui::{self, Ui};

use super::app_commands::AppRegistry;

/// Most entries (commands, submenus, lists) of one menu level.
#[cfg(any(test, feature = "e2e"))]
pub(super) const MAX_ENTRIES: usize = 20;

/// Space kept free below a menu that reaches the bottom of the window.
const MARGIN: f32 = 24.0;

/// `(command id, submenu)`: the submenu (of the command's own menu) each
/// entry goes to; `None` keeps it at the top level of its menu.
pub(super) const LAYOUT: &[(&str, Option<&str>)] = &[
    // ---------------------------------------------------------------- Archivo
    ("file.reopen_closed", Some("Abrir recientes")),
    ("file.eol.crlf", Some(CURRENT_FILE)),
    ("file.eol.lf", Some(CURRENT_FILE)),
    ("file.eol.cr", Some(CURRENT_FILE)),
    ("file.new_menu", Some(NEW_SPECIAL)),
    ("file.new_paste", Some(NEW_SPECIAL)),
    ("file.new_paste_quoted", Some(NEW_SPECIAL)),
    ("file.new_paste_markdown", Some(NEW_SPECIAL)),
    ("file.new_paste_html", Some(NEW_SPECIAL)),
    ("file.open_read_only", Some(OPEN_SPECIAL)),
    ("file.open_binary", Some(OPEN_SPECIAL)),
    ("file.reopen_binary", Some(OPEN_SPECIAL)),
    ("file.reopen_text", Some(OPEN_SPECIAL)),
    ("file.open_range", Some(OPEN_SPECIAL)),
    ("file.open_advanced", Some(OPEN_SPECIAL)),
    ("file.range_edit", Some(OPEN_SPECIAL)),
    ("explorer.open_folder", Some(OPEN_SPECIAL)),
    ("file.reload", Some(CURRENT_FILE)),
    ("file.follow", Some(CURRENT_FILE)),
    ("file.save_with_encoding", Some(CURRENT_FILE)),
    ("file.save_binary", Some(CURRENT_FILE)),
    ("file.rename", Some(CURRENT_FILE)),
    ("file.read_only", Some(CURRENT_FILE)),
    ("file.properties", Some(CURRENT_FILE)),
    ("file.verify", Some(CURRENT_FILE)),
    ("file.verify_after_save", Some(CURRENT_FILE)),
    ("file.verify_now", Some(CURRENT_FILE)),
    ("file.split", Some(CURRENT_FILE)),
    ("file.combine", Some(CURRENT_FILE)),
    ("file.close_all", Some(CLOSE_MANY)),
    ("file.close_others", Some(CLOSE_MANY)),
    ("file.close_unmodified", Some(CLOSE_MANY)),
    ("file.save_close", Some(CLOSE_MANY)),
    ("file.print", Some(PRINT)),
    ("file.print_now", Some(PRINT)),
    ("file.export_pdf", Some(PRINT)),
    // ----------------------------------------------------------------- Editar
    ("hex.copy_hex", Some("Copiado especial")),
    ("hex.copy_text", Some("Copiado especial")),
    ("edit.paste_history", Some("Pegado especial")),
    ("edit.undo_history", Some(UNDO_REPEAT)),
    ("edit.repeat_last", Some(UNDO_REPEAT)),
    ("edit.repeat_n", Some(UNDO_REPEAT)),
    ("edit.open_link", Some(LINKS)),
    ("edit.open_active_string", Some(LINKS)),
    ("markup.heading.0", Some(HEADINGS)),
    ("markup.heading.1", Some(HEADINGS)),
    ("markup.heading.2", Some(HEADINGS)),
    ("markup.heading.3", Some(HEADINGS)),
    ("markup.heading.4", Some(HEADINGS)),
    ("markup.heading.5", Some(HEADINGS)),
    ("markup.heading.6", Some(HEADINGS)),
    // ----------------------------------------------------------------- Buscar
    ("search.find_word_next", Some(MORE_SEARCH)),
    ("search.find_word_prev", Some(MORE_SEARCH)),
    ("search.count", Some(MORE_SEARCH)),
    ("search.in_selection", Some(MORE_SEARCH)),
    ("search.incremental", Some(MORE_SEARCH)),
    ("search.escapes", Some(MORE_SEARCH)),
    ("search.all_tabs", Some(MORE_SEARCH)),
    ("search.clear_highlight", Some(MORE_SEARCH)),
    ("search.bookmark_all", Some(MORE_SEARCH)),
    ("search.batch", Some(MORE_SEARCH)),
    ("grep.next", Some(MORE_SEARCH)),
    ("grep.prev", Some(MORE_SEARCH)),
    ("filter.open", Some(FILTER)),
    ("filter.word", Some(FILTER)),
    ("filter.clear", Some(FILTER)),
    ("filter.extract", Some(FILTER)),
    ("search.goto_bracket", Some(GO_TO)),
    ("search.select_to_bracket", Some(GO_TO)),
    ("search.nav_back", Some(GO_TO)),
    ("search.nav_forward", Some(GO_TO)),
    ("search.last_edit", Some(GO_TO)),
    ("code.goto_definition", Some(GO_TO)),
    ("code.find_references", Some(GO_TO)),
    ("code.document_symbols", Some(GO_TO)),
    ("code.workspace_symbols", Some(GO_TO)),
    ("code.tag_jump", Some(GO_TO)),
    ("code.next_problem", Some(GO_TO)),
    ("code.prev_problem", Some(GO_TO)),
    ("hex.goto", Some(HEX)),
    ("hex.find", Some(HEX)),
    ("hex.find_next", Some(HEX)),
    // -------------------------------------------------------------------- Ver
    ("view.zoom_in", Some(ZOOM)),
    ("view.zoom_out", Some(ZOOM)),
    ("view.zoom_reset", Some(ZOOM)),
    ("view.results_panel", Some(PANELS)),
    ("grep.toggle_results", Some(PANELS)),
    ("datos.panel", Some(PANELS)),
    ("view.bookmarks_panel", Some(PANELS)),
    ("view.outline_panel", Some(PANELS)),
    ("view.markers_panel", Some(PANELS)),
    ("view.open_docs", Some(PANELS)),
    ("code.problems", Some(PANELS)),
    ("code.locations", Some(PANELS)),
    ("explorer.toggle", Some(PANELS)),
    ("explorer.reveal", Some(PANELS)),
    ("explorer.projects", Some(PANELS)),
    ("git.panel", Some(PANELS)),
    ("ai.panel", Some(PANELS)),
    ("view.relative_numbers", Some(AIDS)),
    ("view.ruler", Some(AIDS)),
    ("view.current_line", Some(AIDS)),
    ("view.indent_guides", Some(AIDS)),
    ("view.column_guides", Some(AIDS)),
    ("view.column_guides.edit", Some(AIDS)),
    ("view.highlight_word", Some(AIDS)),
    ("view.change_marks", Some(AIDS)),
    ("view.bracket_match", Some(AIDS)),
    ("view.scroll_marks", Some(AIDS)),
    ("view.minimap", Some(AIDS)),
    ("view.smooth_scroll", Some(AIDS)),
    ("view.char_code", Some(AIDS)),
    ("view.preview", Some(PREVIEW)),
    ("view.preview_sync", Some(PREVIEW)),
    ("view.web", Some(PREVIEW)),
    ("web.open_selection", Some(PREVIEW)),
    ("view.favorites_bar", Some("Barras")),
    ("view.notifications", Some("Barras")),
    ("view.hex_for_binary", Some("Lectura de archivos grandes")),
    // -------------------------------------------------------------- Convertir
    ("sort.asc", Some(SORT)),
    ("sort.desc", Some(SORT)),
    ("sort.ignore_case", Some(SORT)),
    ("sort.natural", Some(SORT)),
    ("sort.numeric", Some(SORT)),
    ("sort.length", Some(SORT)),
    ("sort.column", Some(SORT)),
    ("sort.column_numeric", Some(SORT)),
    ("sort.locale", Some(SORT)),
    ("sort.locale_desc", Some(SORT)),
    ("sort.locale_es", Some(SORT)),
    ("sort.advanced", Some(SORT)),
    ("sort.advanced_repeat", Some(SORT)),
    ("sort.shuffle", Some(SORT)),
    ("sort.words", Some(SORT_BY)),
    ("sort.words_desc", Some(SORT_BY)),
    ("sort.word", Some(SORT_BY)),
    ("sort.date", Some(SORT_BY)),
    ("sort.date_desc", Some(SORT_BY)),
    ("sort.frequency", Some(SORT_BY)),
    ("sort.frequency_desc", Some(SORT_BY)),
    ("sort.ipv4", Some(SORT_BY)),
    ("sort.ipv4_desc", Some(SORT_BY)),
    ("sort.ipv6", Some(SORT_BY)),
    ("sort.ipv6_desc", Some(SORT_BY)),
    ("sort.similarity", Some(SORT_BY)),
    ("sort.group_similar", Some(SORT_BY)),
    ("sort.split_sort", Some(SORT_BY)),
    ("sort.unique", Some(DEDUPE)),
    ("sort.dedupe_adjacent", Some(DEDUPE)),
    ("sort.dedupe_global", Some(DEDUPE)),
    ("sort.dedupe_last", Some(DEDUPE)),
    ("sort.dedupe_options", Some(DEDUPE)),
    ("sort.split_dedupe", Some(DEDUPE)),
    ("sort.unique_count", Some(DEDUPE)),
    ("sort.duplicates_advanced", Some(DEDUPE)),
    ("sort.bookmark_duplicates", Some(DEDUPE)),
    // -------------------------------------------------------------------- CSV
    ("csv.sort_asc", Some(CSV_SORT)),
    ("csv.sort_desc", Some(CSV_SORT)),
    ("csv.sort", Some(CSV_SORT)),
    ("csv.dedupe", Some(CSV_SORT)),
    ("csv.sort_columns", Some(CSV_SORT)),
    ("csv.sort_columns_desc", Some(CSV_SORT)),
    ("csv.validate", Some(CSV_CHECK)),
    ("csv.problems", Some(CSV_CHECK)),
    ("csv.next_problem", Some(CSV_CHECK)),
    ("csv.trim", Some(CSV_CONTENT)),
    ("csv.upper", Some(CSV_CONTENT)),
    ("csv.lower", Some(CSV_CONTENT)),
    ("csv.title", Some(CSV_CONTENT)),
    ("csv.clear_columns", Some(CSV_CONTENT)),
    ("csv.fill", Some(CSV_CONTENT)),
    ("csv.flash_fill", Some(CSV_CONTENT)),
    ("csv.combine", Some(CSV_CONTENT)),
    ("csv.split", Some(CSV_CONTENT)),
    ("csv.hide_columns", Some(CSV_WIDTH)),
    ("csv.unhide_columns", Some(CSV_WIDTH)),
    ("csv.reset_width", Some(CSV_WIDTH)),
    ("csv.wider", Some(CSV_WIDTH)),
    ("csv.narrower", Some(CSV_WIDTH)),
    ("csv.align", Some(CSV_WIDTH)),
    ("csv.align_right", Some(CSV_WIDTH)),
    ("csv.unalign", Some(CSV_WIDTH)),
    // ----------------------------------------------------------- Herramientas
    ("compare.ignore_case", Some(COMPARE_OPTIONS)),
    ("compare.ws_exact", Some(COMPARE_OPTIONS)),
    ("compare.ws_edges", Some(COMPARE_OPTIONS)),
    ("compare.ws_amount", Some(COMPARE_OPTIONS)),
    ("compare.ws_all", Some(COMPARE_OPTIONS)),
    ("compare.ignore_eol", Some(COMPARE_OPTIONS)),
    ("compare.ignore_blank_lines", Some(COMPARE_OPTIONS)),
    ("compare.ignore_comments", Some(COMPARE_OPTIONS)),
    ("compare.ignore_encoding", Some(COMPARE_OPTIONS)),
    ("compare.wrap", Some(COMPARE_OPTIONS)),
    ("compare.sync_carets", Some(COMPARE_OPTIONS)),
    ("tools.stats", Some(UTILITIES)),
    ("tools.regex", Some(UTILITIES)),
    ("tools.checksum", Some(UTILITIES)),
    ("tools.word_count", Some(UTILITIES)),
    ("tools.external", Some(SYSTEM)),
    ("tools.associate", Some(SYSTEM)),
    ("tools.active_strings", Some(SYSTEM)),
    // ---------------------------------------------------------------- Ventana
    ("window.split_horizontal", Some(SPLIT)),
    ("window.split_vertical", Some(SPLIT)),
    ("window.unsplit", Some(SPLIT)),
    ("window.sync_scroll", Some(SPLIT)),
    ("window.move_to_other_group", Some(GROUPS)),
    ("window.move_to_new_group", Some(GROUPS)),
    ("window.join_groups", Some(GROUPS)),
    ("window.arrange_columns", Some(GROUPS)),
    ("window.arrange_rows", Some(GROUPS)),
    ("window.tile", Some(GROUPS)),
    ("window.cascade", Some(GROUPS)),
    ("window.start", Some(WINDOW_START)),
    ("window.minimize_all", Some(WINDOW_START)),
    ("window.remember_geometry", Some(WINDOW_START)),
    ("window.start_on_launch", Some(WINDOW_START)),
    ("window.tray", Some(WINDOW_START)),
];

const NEW_SPECIAL: &str = "Nuevo especial";
const OPEN_SPECIAL: &str = "Abrir especial";
const CURRENT_FILE: &str = "Archivo actual";
const CLOSE_MANY: &str = "Cerrar varias";
const PRINT: &str = "Imprimir y exportar";
const UNDO_REPEAT: &str = "Historial y repetición";
const LINKS: &str = "Enlaces y cadenas activas";
const HEADINGS: &str = "Títulos (Markdown / HTML)";
const MORE_SEARCH: &str = "Más opciones de búsqueda";
const FILTER: &str = "Filtro";
const GO_TO: &str = "Ir a";
const HEX: &str = "Hexadecimal";
const ZOOM: &str = "Zoom";
const PANELS: &str = "Paneles";
const AIDS: &str = "Ayudas visuales";
const PREVIEW: &str = "Vista previa y web";
const SORT: &str = "Ordenar";
const SORT_BY: &str = "Ordenar por tipo de dato";
const DEDUPE: &str = "Quitar duplicados";
const CSV_SORT: &str = "Ordenar filas y columnas";
const CSV_CHECK: &str = "Validación";
const CSV_CONTENT: &str = "Contenido de las columnas";
const CSV_WIDTH: &str = "Ancho y alineación";
const COMPARE_OPTIONS: &str = "Opciones de comparación";
const UTILITIES: &str = "Utilidades";
const SYSTEM: &str = "Integración con el sistema";
const SPLIT: &str = "División";
const GROUPS: &str = "Grupos de pestañas";
const WINDOW_START: &str = "Ventana e inicio";

/// Applies [`LAYOUT`] to `r` (ids this build does not register are
/// skipped: some commands exist only on Windows).
pub(super) fn apply(r: &mut AppRegistry) {
    for (id, sub) in LAYOUT {
        r.set_submenu(id, *sub);
    }
}

/// Runs `add` inside a vertical scroll area no taller than the space left
/// below the menu (at least half the window): a menu taller than the
/// window scrolls instead of falling off the screen.
pub(super) fn menu_scroll<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    let screen = ui.ctx().content_rect();
    let below = screen.bottom() - ui.cursor().top() - MARGIN;
    let max = below
        .max(screen.height() * 0.5)
        .min(screen.height() - 2.0 * MARGIN)
        .max(80.0);
    egui::ScrollArea::vertical()
        .id_salt(ui.scope_id().with("menu-scroll"))
        .max_height(max)
        .auto_shrink([true, true])
        .show(ui, add)
        .inner
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{Menu, MenuNode};

    fn entries(nodes: &[MenuNode]) -> usize {
        nodes
            .iter()
            .filter(|n| !matches!(n, MenuNode::Separator))
            .count()
    }

    /// No menu level has more than MAX_ENTRIES direct entries.
    #[test]
    fn menu_levels_are_short() {
        let r = super::super::app_commands::build_registry();
        let mut bad = Vec::new();
        for m in Menu::ALL {
            let tree = r.menu_tree(m);
            if entries(&tree) > MAX_ENTRIES {
                let names: Vec<String> = tree
                    .iter()
                    .filter_map(|n| match n {
                        MenuNode::Command(i) => Some(r.commands()[*i].id.to_string()),
                        MenuNode::Submenu(s, _) => Some(format!("›{s}")),
                        MenuNode::Widget(_) => Some("(lista)".into()),
                        MenuNode::Separator => None,
                    })
                    .collect();
                bad.push(format!("{} ({}): {names:?}", m.title(), entries(&tree)));
            }
            for n in &tree {
                if let MenuNode::Submenu(name, items) = n {
                    if entries(items) > MAX_ENTRIES {
                        bad.push(format!("{} › {name} ({})", m.title(), entries(items)));
                    }
                }
            }
        }
        assert!(bad.is_empty(), "menús demasiado largos: {bad:?}");
    }

    /// The arrangement only moves entries between levels of the same
    /// menu: every command that had a menu entry still has one (in the
    /// same menu), and every id of the table is a command with a menu
    /// entry (or one registered only on Windows).
    #[test]
    fn every_menu_entry_is_kept() {
        let before = super::super::app_commands::build_registry_unarranged();
        let after = super::super::app_commands::build_registry();
        let placed = |r: &AppRegistry| -> Vec<(&'static str, Menu)> {
            r.commands()
                .iter()
                .filter_map(|c| c.menu.map(|p| (c.id, p.menu)))
                .collect()
        };
        assert_eq!(placed(&before), placed(&after));
        let mut in_tree = std::collections::HashSet::new();
        fn walk(nodes: &[MenuNode], out: &mut std::collections::HashSet<usize>) {
            for n in nodes {
                match n {
                    MenuNode::Command(i) => {
                        out.insert(*i);
                    }
                    MenuNode::Submenu(_, items) => walk(items, out),
                    _ => {}
                }
            }
        }
        for m in Menu::ALL {
            walk(&after.menu_tree(m), &mut in_tree);
        }
        for (i, c) in after.commands().iter().enumerate() {
            assert_eq!(c.menu.is_some(), in_tree.contains(&i), "{}", c.id);
        }
        let windows_only = ["window.tray", "plugins.manage"];
        for (id, _) in LAYOUT {
            let ok = after.get(id).is_some_and(|c| c.menu.is_some());
            assert!(
                ok || windows_only.contains(id),
                "{id} no tiene entrada de menú"
            );
        }
        // No id twice in the table.
        let mut seen = std::collections::HashSet::new();
        assert!(LAYOUT.iter().all(|(id, _)| seen.insert(*id)));
    }

    /// Every text of the menus and the palette has an English entry:
    /// menu titles, submenus, command names, tooltips and disabled
    /// reasons, and every `tr("…")` / `trf("…")` literal in the sources.
    /// `MYEDIT_WRITE_I18N=1` writes the missing ones to
    /// `target/i18n-missing.tsv`.
    #[test]
    fn every_text_has_english() {
        use std::collections::BTreeSet;
        let reg = super::super::app_commands::build_registry();
        let mut want: BTreeSet<String> = BTreeSet::new();
        for m in Menu::ALL {
            want.insert(m.title().to_string());
            fn walk(n: &[MenuNode], w: &mut BTreeSet<String>) {
                for x in n {
                    if let MenuNode::Submenu(name, kids) = x {
                        w.insert(name.to_string());
                        walk(kids, w);
                    }
                }
            }
            walk(&reg.menu_tree(m), &mut want);
        }
        for c in reg.commands() {
            if c.id.starts_with("macro.user.") || c.id.starts_with("menu.user.") {
                continue;
            }
            want.insert(c.name.to_string());
            if let Some(t) = c.tooltip {
                want.insert(t.to_string());
            }
        }
        let re = regex::Regex::new(r#"\btrf?\(\s*"((?:[^"\\]|\\.)*)""#).unwrap();
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = vec![dir.clone()];
        while let Some(d) = files.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    files.push(p);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    let text = std::fs::read_to_string(&p).unwrap();
                    for c in re.captures_iter(&text) {
                        want.insert(c[1].replace("\\\"", "\"").replace("\\n", "\n"));
                    }
                }
            }
        }
        let missing: Vec<&String> = want
            .iter()
            .filter(|s| crate::i18n::english(s).is_none())
            .collect();
        if std::env::var_os("MYEDIT_WRITE_I18N").is_some() {
            let out = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/i18n-missing.tsv");
            let body: String = missing.iter().map(|s| format!("{s}\n")).collect();
            std::fs::write(out, body).unwrap();
        }
        assert!(
            missing.is_empty(),
            "{} textos sin inglés, p. ej.: {:?}",
            missing.len(),
            &missing[..missing.len().min(20)]
        );
    }

    /// The EmEditor id table (macros and plug-ins): every value is the
    /// one of its name in the plug-in SDK and every command exists.
    #[test]
    fn eeid_table_matches_sdk_and_registry() {
        let reg = super::super::app_commands::build_registry();
        let sdk = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../myedit-plugins/src/sdk.rs"),
        )
        .unwrap();
        let mut consts = std::collections::HashMap::new();
        for l in sdk.lines() {
            let Some(rest) = l.trim().strip_prefix("pub const ") else {
                continue;
            };
            let Some((name, v)) = rest.split_once(": u32 = ") else {
                continue;
            };
            let v = v.trim_end_matches(';');
            let n = match v.strip_prefix("0x") {
                Some(h) => u32::from_str_radix(h, 16).ok(),
                None => v.parse().ok(),
            };
            if let Some(n) = n {
                consts.insert(name.to_string(), n);
            }
        }
        assert!(crate::macros::eeids::TABLE.len() > 300);
        for (n, name, t) in crate::macros::eeids::TABLE {
            if let Some(v) = consts.get(*name) {
                assert_eq!(v, n, "{name}");
            }
            if let crate::macros::eeids::Target::Command(c) = t {
                assert!(reg.index_of(c).is_some(), "{name}: {c} no existe");
            }
        }
    }
}
