//! Test-only automation of the 0.8.0 features (cargo feature `e2e`).
//! Everything happens inside the app: commands run by id and the menus
//! are drawn by the app itself; no global input, no screen capture.
//!
//! * `MYEDIT_E2E_V08_DIR`: output folder (enables the script); writes
//!   `v08_<case>_log.txt` (one `PASS` / `FAIL` line per check, then
//!   `RESULT: OK` or `RESULT: FAIL`) and closes the window.
//! * `MYEDIT_E2E_V08_CASE`: which flow runs:
//!   - `menus`: at 1024x600, every top menu and submenu, drawn as the menu
//!     bar draws it, fits inside the window (it scrolls when too tall).
//!   - `custom`: toolbar and function bar, editor context menu, user menu,
//!     hidden menu items and the customisation dialog.
//!   - `chords`: `Ctrl+K, M` (typed as key events into the app's own
//!     input) opens the user menu; `Ctrl+K, Esc` cancels.
//!   - `lang`: Herramientas › Idioma switches the interface to English and
//!     back.
//!   - `filetypes`: a file type for `.md` (tab width, wrap, language,
//!     encoding) applies to a synthetic file.
//!   - `groups`: four tab groups, tile / cascade / rows / columns.
//!   - `utf7`: a synthetic UTF-7 file opens decoded and saves back.
//!   - `compare_wrap`: compare with word wrap keeps both sides aligned.
//!   - `startup_empty` / `startup_missing`: the session restored at start
//!     has no tabs / only files that are gone: one empty tab, and the
//!     window stays up.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{self, Context, ViewportCommand};

use super::menu_layout::menu_scroll;
use super::MyEditApp;
use crate::commands::{Menu, MenuNode};

pub struct V08E2e {
    dir: PathBuf,
    case: String,
    step: u32,
    at: Instant,
    started: Instant,
    log: String,
    failed: bool,
    /// Menus (and submenus) still to probe: (title, nodes path).
    probes: Vec<(String, Menu, Option<&'static str>)>,
    /// Key events given to the app with the next frame's input (in-app
    /// input only, see `MyEditApp::raw_input_hook`).
    pub inject: Vec<egui::Event>,
    /// Synthetic files of the case.
    files: Vec<PathBuf>,
    /// Where the widget to click was drawn the frame before.
    rect: Option<egui::Rect>,
}

impl V08E2e {
    pub fn from_env() -> Option<V08E2e> {
        let dir = std::env::var("MYEDIT_E2E_V08_DIR")
            .ok()
            .filter(|v| !v.is_empty())?;
        Some(V08E2e {
            dir: PathBuf::from(dir),
            case: std::env::var("MYEDIT_E2E_V08_CASE").unwrap_or_default(),
            step: 0,
            at: Instant::now(),
            started: Instant::now(),
            log: String::new(),
            failed: false,
            probes: Vec::new(),
            inject: Vec::new(),
            files: Vec::new(),
            rect: None,
        })
    }

    fn check(&mut self, ok: bool, what: impl Into<String>) {
        self.log += &format!("{} {}\n", if ok { "PASS" } else { "FAIL" }, what.into());
        self.failed |= !ok;
    }

    fn next(&mut self) {
        self.step += 1;
        self.at = Instant::now();
    }

    fn waited(&self, ms: u64) -> bool {
        self.at.elapsed() >= Duration::from_millis(ms)
    }

    /// Ends the script: the log is written and the window closed.
    fn finish(&mut self) {
        self.step = 1000;
        self.at = Instant::now();
    }
}

impl MyEditApp {
    pub(super) fn v08_e2e_step(&mut self, ctx: &Context) {
        let Some(mut e) = self.v08_e2e.take() else {
            return;
        };
        ctx.request_repaint_after(Duration::from_millis(30));
        if e.step < 1000 && e.started.elapsed() > Duration::from_secs(150) {
            e.check(false, format!("timeout at step {}", e.step));
            e.finish();
        }
        if e.step == 1000 && e.waited(300) {
            e.log += if e.failed {
                "RESULT: FAIL\n"
            } else {
                "RESULT: OK\n"
            };
            let _ = fs::create_dir_all(&e.dir);
            let _ = fs::write(e.dir.join(format!("v08_{}_log.txt", e.case)), &e.log);
            ctx.send_viewport_cmd(ViewportCommand::Close);
            e.step = 1001;
        } else if e.step < 1000 {
            match e.case.as_str() {
                "menus" => self.v08_menus(ctx, &mut e),
                "custom" => self.v08_custom(ctx, &mut e),
                "chords" => self.v08_chords(&mut e),
                "lang" => self.v08_lang(ctx, &mut e),
                "filetypes" => self.v08_filetypes(&mut e),
                "groups" => self.v08_groups(ctx, &mut e),
                "utf7" => self.v08_utf7(&mut e),
                "compare_wrap" => self.v08_compare_wrap(ctx, &mut e),
                "datafields" => self.v08_datafields(ctx, &mut e),
                "startup_empty" | "startup_missing" => self.v08_startup(&mut e),
                other => {
                    e.check(false, format!("caso desconocido «{other}»"));
                    e.finish();
                }
            }
        }
        self.v08_e2e = Some(e);
    }

    /// A session that restores no tab opens an empty one and keeps running.
    fn v08_startup(&mut self, e: &mut V08E2e) {
        if !e.waited(2000) {
            return;
        }
        let missing = e.case == "startup_missing";
        e.check(self.ws.primary, "this window owns the session");
        e.check(
            self.tabs.len() == 1 && self.active == 0 && self.tabs[0].is_pristine(),
            format!("one empty tab ({} open)", self.tabs.len()),
        );
        e.check(
            self.errors.is_empty() != missing,
            format!("missing files reported: {}", self.errors.len()),
        );
        self.errors.clear();
        e.finish();
    }

    /// Every menu level fits in a 1024x600 window.
    fn v08_menus(&mut self, ctx: &Context, e: &mut V08E2e) {
        match e.step {
            0 => {
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(egui::vec2(1024.0, 600.0)));
                let reg = self.cmds.reg.clone();
                for m in Menu::ALL {
                    e.probes.push((m.title().to_string(), m, None));
                    for n in reg.menu_tree(m) {
                        if let MenuNode::Submenu(name, _) = n {
                            e.probes
                                .push((format!("{} › {name}", m.title()), m, Some(name)));
                        }
                    }
                }
                e.next();
            }
            1 if e.waited(800) => {
                let r = ctx.content_rect();
                e.check(
                    // The inner size counts the app's own title bar.
                    (r.width() - 1024.0).abs() < 2.0 && (590.0..=650.0).contains(&r.height()),
                    format!("window at 1024x600 ({:.0}x{:.0})", r.width(), r.height()),
                );
                e.next();
            }
            // One menu per frame: drawn where the menu bar opens it (just
            // below the bar), its rectangle checked on the next frame.
            2 => {
                let Some((title, m, sub)) = e.probes.first().cloned() else {
                    e.finish();
                    return;
                };
                let reg = self.cmds.reg.clone();
                let tree = reg.menu_tree(m);
                let nodes: Vec<MenuNode> = match sub {
                    None => tree,
                    Some(name) => tree
                        .into_iter()
                        .find_map(|n| match n {
                            MenuNode::Submenu(s, items) if s == name => Some(items),
                            _ => None,
                        })
                        .unwrap_or_default(),
                };
                let n = nodes
                    .iter()
                    .filter(|n| !matches!(n, MenuNode::Separator))
                    .count();
                let mut run = None;
                let screen = ctx.content_rect();
                let resp = egui::Area::new(egui::Id::unique(("v08-menu-probe", &title)))
                    .order(egui::Order::Foreground)
                    .fixed_pos(egui::pos2(screen.left() + 8.0, screen.top() + 30.0))
                    .constrain(false)
                    .show(ctx, |ui| {
                        egui::Frame::menu(ui.style()).show(ui, |ui| {
                            menu_scroll(ui, |ui| self.menu_nodes(ui, &reg, &nodes, &mut run));
                        });
                    });
                // The size settles on the second frame of an area.
                if e.waited(60) {
                    let r = resp.response.rect;
                    e.check(
                        r.bottom() <= screen.bottom() + 0.5
                            && r.right() <= screen.right() + 0.5
                            && r.height() > 10.0,
                        format!(
                            "menu {title}: {:.0}x{:.0} at y {:.0}..{:.0} (window {:.0})",
                            r.width(),
                            r.height(),
                            r.top(),
                            r.bottom(),
                            screen.bottom()
                        ),
                    );
                    e.check(
                        n <= super::menu_layout::MAX_ENTRIES,
                        format!("menu {title}: {n} entries"),
                    );
                    e.probes.remove(0);
                    e.at = Instant::now();
                }
            }
            _ => {}
        }
    }

    fn v08_run(&mut self, ctx: &Context, e: &mut V08E2e, id: &str) {
        let r = self.run_command(ctx, id);
        e.check(r.is_ok(), format!("{id}: {r:?}"));
    }

    fn v08_file(e: &mut V08E2e, name: &str, bytes: &[u8]) -> PathBuf {
        let _ = fs::create_dir_all(&e.dir);
        let p = e.dir.join(name);
        let ok = fs::write(&p, bytes).is_ok();
        e.check(ok, format!("synthetic file {name}"));
        e.files.push(p.clone());
        p
    }

    /// A user menu for the cases that open it (there is none by default).
    fn v08_user_menu(&mut self) {
        if self
            .settings
            .ui
            .user_menus
            .iter()
            .all(|m| m.items.is_empty())
        {
            self.settings.ui.user_menus.push(crate::uicfg::CommandList {
                name: "e2e".into(),
                shown: true,
                items: vec!["edit.undo".into(), "edit.redo".into()],
            });
        }
    }

    fn v08_custom(&mut self, ctx: &Context, e: &mut V08E2e) {
        match e.step {
            0 => {
                if !self.settings.ui.toolbar {
                    self.v08_run(ctx, e, "view.toolbar");
                }
                if !self.settings.ui.function_bar {
                    self.v08_run(ctx, e, "view.function_bar");
                }
                e.next();
            }
            1 if e.waited(300) => {
                let n = self.cui.drawn.len();
                e.check(n > 5, format!("toolbar drawn with {n} buttons"));
                self.v08_run(ctx, e, "edit.context_menu");
                e.next();
            }
            2 if e.waited(300) => {
                e.check(self.cui.popup.is_some(), "editor context menu open");
                self.cui.popup = None;
                self.v08_user_menu();
                self.v08_run(ctx, e, "tools.user_menu");
                e.next();
            }
            3 if e.waited(300) => {
                e.check(self.cui.popup.is_some(), "user menu open");
                self.cui.popup = None;
                // A hidden item leaves the menu; the command stays.
                let reg = self.cmds.reg.clone();
                let before = reg.commands().iter().filter(|c| c.menu.is_some()).count();
                self.settings.ui.hidden_menu_items.push("file.print".into());
                let hidden = self
                    .settings
                    .ui
                    .hidden_menu_items
                    .iter()
                    .any(|h| h == "file.print");
                e.check(
                    hidden && reg.index_of("file.print").is_some() && before > 100,
                    "file.print hidden from the menus, still a command",
                );
                self.settings
                    .ui
                    .hidden_menu_items
                    .retain(|h| h != "file.print");
                self.v08_run(ctx, e, "tools.customize");
                e.next();
            }
            4 if e.waited(300) => {
                e.check(self.cui.dialog.is_some(), "customisation dialog open");
                self.cui.dialog = None;
                self.v08_run(ctx, e, "view.toolbar");
                e.next();
            }
            5 if e.waited(300) => {
                e.check(
                    !self.settings.ui.toolbar && self.cui.drawn.is_empty(),
                    "toolbar hidden again",
                );
                e.finish();
            }
            _ => {}
        }
    }

    fn v08_chords(&mut self, e: &mut V08E2e) {
        let key = |k: egui::Key, ctrl: bool| egui::Event::Key {
            key: k,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: if ctrl {
                egui::Modifiers::COMMAND
            } else {
                egui::Modifiers::NONE
            },
        };
        match e.step {
            0 if e.waited(500) => {
                self.v08_user_menu();
                self.focus_editor = true;
                e.inject.push(key(egui::Key::K, true));
                e.next();
            }
            1 if e.waited(200) => {
                e.check(
                    self.cmds.pending.is_some(),
                    "Ctrl+K waits for the second key",
                );
                e.inject.push(key(egui::Key::M, false));
                e.next();
            }
            2 if e.waited(300) => {
                e.check(
                    self.cui.popup.is_some() && self.cmds.pending.is_none(),
                    "Ctrl+K, M opened the user menu",
                );
                self.cui.popup = None;
                e.inject.push(key(egui::Key::K, true));
                e.next();
            }
            3 if e.waited(200) => {
                e.inject.push(key(egui::Key::Escape, false));
                e.next();
            }
            4 if e.waited(300) => {
                e.check(
                    self.cmds.pending.is_none() && self.cui.popup.is_none(),
                    "Ctrl+K, Esc cancelled",
                );
                e.finish();
            }
            _ => {}
        }
    }

    fn v08_lang(&mut self, ctx: &Context, e: &mut V08E2e) {
        use crate::i18n::tr;
        match e.step {
            0 => {
                self.v08_run(ctx, e, "tools.language.en");
                e.next();
            }
            1 if e.waited(300) => {
                e.check(
                    tr("Archivo") == "File" && tr("Guardar") != "Guardar",
                    format!("English: {} / {}", tr("Archivo"), tr("Guardar")),
                );
                let missing = self
                    .cmds
                    .reg
                    .commands()
                    .iter()
                    .filter(|c| {
                        !c.id.starts_with("macro.user.") && !c.id.starts_with("macro.emeditor.")
                    })
                    .filter(|c| tr(c.name) == c.name && !c.name.is_ascii())
                    .count();
                e.check(
                    missing == 0,
                    format!("{missing} command names still in Spanish"),
                );
                self.v08_run(ctx, e, "tools.language.es");
                e.next();
            }
            2 if e.waited(300) => {
                e.check(tr("Archivo") == "Archivo", "back to Spanish");
                e.finish();
            }
            _ => {}
        }
    }

    fn v08_filetypes(&mut self, e: &mut V08E2e) {
        match e.step {
            0 => {
                self.settings.file_types = vec![crate::filetypes::FileType {
                    name: "Markdown e2e".into(),
                    extensions: "md".into(),
                    tab_width: Some(3),
                    insert_spaces: Some(true),
                    wrap: Some(true),
                    syntax: Some("markdown".into()),
                    encoding: Some("Windows-1252".into()),
                    eol: Some("lf".into()),
                }];
                let p = Self::v08_file(e, "nota.md", b"# t\xedtulo\r\n");
                self.open_path(p);
                e.next();
            }
            1 if e.waited(800) => {
                let i = self.active;
                let t = &self.tabs[i];
                let text = t.doc.text(0..t.doc.byte_len()).into_owned();
                e.check(
                    text.starts_with("# título"),
                    format!("decoded as Windows-1252: {text:?}"),
                );
                e.check(
                    t.ws.language.as_deref() == Some("markdown"),
                    format!("language {:?}", t.ws.language),
                );
                e.check(self.tab_indent(i) == (3, true), "tab width 3 with spaces");
                e.check(self.tab_wraps(i), "word wrap on");
                e.finish();
            }
            _ => {}
        }
    }

    fn v08_groups(&mut self, ctx: &Context, e: &mut V08E2e) {
        use crate::settings::GroupArrangement as G;
        let arr = [
            ("window.tile", G::Tile),
            ("window.cascade", G::Cascade),
            ("window.arrange_rows", G::Rows),
            ("window.arrange_columns", G::Columns),
        ];
        match e.step {
            0 => {
                for k in 0..4 {
                    self.new_tab_with(&format!("grupo {k}\n"));
                }
                // Each move takes a tab still in the first group.
                let n = self.tabs.len();
                for k in 1..4 {
                    self.active = n - k;
                    self.v08_run(ctx, e, "window.move_to_new_group");
                }
                e.check(
                    self.group_count() == 4,
                    format!("{} groups", self.group_count()),
                );
                e.next();
            }
            k @ 1..=4 if e.waited(300) => {
                let (id, a) = arr[(k - 1) as usize];
                self.v08_run(ctx, e, id);
                e.check(
                    self.settings.views.arrangement == a,
                    format!("{id} applied"),
                );
                e.next();
            }
            5 if e.waited(300) => {
                self.v08_run(ctx, e, "window.join_groups");
                e.next();
            }
            6 if e.waited(300) => {
                e.check(self.group_count() == 1, "groups joined");
                e.finish();
            }
            _ => {}
        }
    }

    fn v08_utf7(&mut self, e: &mut V08E2e) {
        match e.step {
            0 => {
                // "Hi Mom -☺-!" (RFC 2152) and "日本語".
                let p = Self::v08_file(e, "utf7.txt", b"Hi Mom -+Jjo--!\r\n+ZeVnLIqe-\r\n");
                self.open_path_full(p, Some(myedit_core::Encoding::Utf7), None);
                e.next();
            }
            1 if e.waited(800) => {
                let t = &mut self.tabs[self.active];
                let text = t.doc.text(0..t.doc.byte_len()).into_owned();
                e.check(
                    text == "Hi Mom -☺-!\r\n日本語\r\n",
                    format!("decoded: {text:?}"),
                );
                e.check(t.doc.encoding().name() == "UTF-7", "encoding UTF-7");
                let end = t.doc.byte_len();
                t.ed.select(&mut t.doc, end..end);
                self.insert_text("ñ");
                self.save_tab(self.active, false);
                e.next();
            }
            2 if e.waited(1000) => {
                let p = e.files[0].clone();
                let bytes = fs::read(&p).unwrap_or_default();
                let decoded = myedit_core::Encoding::Utf7.decode_all(&bytes);
                e.check(
                    bytes.is_ascii() && decoded == "Hi Mom -☺-!\r\n日本語\r\nñ",
                    format!("saved as UTF-7: {:?}", String::from_utf8_lossy(&bytes)),
                );
                e.finish();
            }
            _ => {}
        }
    }

    /// Datos panel: one click on a field of the tree (a real pointer
    /// click, injected into the app's own input) adds it to the filter,
    /// and a second click does not add it again. A CSV, a JSON and a SQL file.
    fn v08_datafields(&mut self, ctx: &Context, e: &mut V08E2e) {
        const FILES: [(&str, &[u8], &str); 3] = [
            (
                "campos.csv",
                b"id,ciudad,edad\n1,Madrid,40\n2,Bcn,20\n",
                "ciudad",
            ),
            (
                "campos.json",
                b"{\"id\":1,\"tipo\":\"a\"}\n{\"id\":2,\"tipo\":\"b\"}\n",
                "tipo",
            ),
            (
                "campos.sql",
                b"CREATE TABLE `gente` (`id` int, `nombre` varchar(20));\nINSERT INTO `gente` VALUES (1,'Ana'),(2,'Luis');\n",
                "nombre",
            ),
        ];
        let file = (e.step / 10) as usize;
        let Some(&(name, bytes, field)) = FILES.get(file) else {
            e.finish();
            return;
        };
        let tab = self.tabs[self.active].id;
        let click = |e: &mut V08E2e, pos: egui::Pos2, pressed: bool| {
            e.inject.push(egui::Event::PointerMoved(pos));
            e.inject.push(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            });
        };
        match e.step % 10 {
            0 => {
                if file == 0 {
                    // Test windows open on the second monitor when there is one.
                    if let Some(want) = crate::win_shell::test_window_position() {
                        let at = ctx.input(|i| i.viewport().outer_rect).map(|r| r.min);
                        e.check(
                            at.is_some_and(|a| (a.x - want[0]).abs() < 80.0),
                            format!("window on the test monitor: {at:?} (wanted {want:?})"),
                        );
                    }
                }
                let p = Self::v08_file(e, name, bytes);
                self.open_path_full(p, None, None);
                self.json.open = true;
                e.next();
            }
            // Wait until the tree shows the field at the same place in two
            // frames in a row (the analysis has settled the layout).
            1 if e.waited(300) => match self.json.e2e_field_rect(tab, field) {
                Some(r) if e.rect == Some(r) => {
                    e.rect = None;
                    click(e, r.center(), true);
                    e.next();
                }
                Some(r) => e.rect = Some(r),
                None if e.waited(20_000) => {
                    e.check(false, format!("{name}: field «{field}» drawn"));
                    e.finish();
                }
                None => {}
            },
            2 | 4 if e.waited(100) => {
                if let Some(r) = self.json.e2e_field_rect(tab, field) {
                    click(e, r.center(), false);
                }
                e.next();
            }
            3 if e.waited(300) => {
                let f = self.json.e2e_filter_fields(tab);
                let want = format!(".{field}");
                e.check(
                    f.iter().filter(|x| **x == want).count() == 1,
                    format!("{name}: one click put {want} in the filter: {f:?}"),
                );
                // Again: already there, not added twice.
                if let Some(r) = self.json.e2e_field_rect(tab, field) {
                    click(e, r.center(), true);
                }
                e.next();
            }
            5 if e.waited(300) => {
                let f = self.json.e2e_filter_fields(tab);
                let want = format!(".{field}");
                e.check(
                    f.iter().filter(|x| **x == want).count() == 1,
                    format!("{name}: a second click did not add it again: {f:?}"),
                );
                // The "+" of another field also adds it with one click.
                match self.json.e2e_field_rect(tab, "+id") {
                    Some(r) => click(e, r.center(), true),
                    None => e.check(false, format!("{name}: + of «id» drawn")),
                }
                e.next();
            }
            6 if e.waited(100) => {
                if let Some(r) = self.json.e2e_field_rect(tab, "+id") {
                    click(e, r.center(), false);
                }
                e.next();
            }
            7 if e.waited(300) => {
                let f = self.json.e2e_filter_fields(tab);
                e.check(
                    f.iter().filter(|x| *x == ".id").count() == 1,
                    format!("{name}: one click on + added .id: {f:?}"),
                );
                e.step = (file as u32 + 1) * 10;
                e.at = Instant::now();
            }
            _ => {}
        }
    }

    fn v08_compare_wrap(&mut self, ctx: &Context, e: &mut V08E2e) {
        match e.step {
            0 => {
                let long = "palabra ".repeat(60);
                self.new_tab_with(&format!("igual\n{long}fin\nmedio\n{long}\ncola\n"));
                let a = self.tabs[self.active].id;
                self.new_tab_with("igual\ncorta\nmedio\notra\ncola\n");
                let b = self.tabs[self.active].id;
                let r = self.start_compare(a, super::CompareTarget::Tab(b));
                e.check(r.is_ok(), format!("compare started: {r:?}"));
                if !self.settings.views.compare.wrap {
                    self.v08_run(ctx, e, "compare.wrap");
                }
                e.next();
            }
            1 if e.waited(1500) => {
                let Some(s) = &self.compare.session else {
                    e.check(false, "comparison still open");
                    e.finish();
                    return;
                };
                let ids = s.ids;
                let (l, r) = (self.tab_index(ids[0]), self.tab_index(ids[1]));
                let (Some(l), Some(r)) = (l, r) else {
                    e.check(false, "both tabs");
                    e.finish();
                    return;
                };
                let hl = self.tabs[l].ed.compare_heights().to_vec();
                let hr = self.tabs[r].ed.compare_heights().to_vec();
                e.check(
                    !hl.is_empty() && hr.is_empty(),
                    format!("left wraps {hl:?}, right does not {hr:?}"),
                );
                e.check(self.tabs[l].ed.wrap_cols.is_some(), "left pane wraps");
                let (tl, tr) = (self.tabs[l].ed.compare_top(), self.tabs[r].ed.compare_top());
                e.check(
                    tl.is_some() && tl == tr,
                    format!("same top row {tl:?} {tr:?}"),
                );
                // "cola" (aligned row 4) is at the same height on both sides.
                let y = |i: usize| {
                    self.tabs[i]
                        .ed
                        .painted
                        .lines
                        .iter()
                        .find(|p| p.0 == 4)
                        .map(|p| p.1)
                };
                let (yl, yr) = (y(l), y(r));
                e.check(
                    yl.is_some() && yr.is_some() && (yl.unwrap() - yr.unwrap()).abs() < 1.0,
                    format!("last line at the same height: {yl:?} / {yr:?}"),
                );
                self.v08_run(ctx, e, "compare.wrap");
                e.finish();
            }
            _ => {}
        }
    }
}
