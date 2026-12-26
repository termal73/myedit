//! Test-only automation of the split window, tab groups and hex view
//! (cargo feature `e2e`). Everything happens inside the app: commands run
//! by id, keys and text are added to egui's own input for this window, and
//! screenshots come from egui (no global input, no screen capture).
//!
//! * `MYEDIT_E2E_VIEWS_DIR`: output folder (enables the script): writes
//!   `views_log.txt` (one `PASS` / `FAIL` line per check, then
//!   `RESULT: OK` or `RESULT: FAIL`) and `split.bmp`, `groups.bmp`,
//!   `hex.bmp`, `big.bmp`; then closes the window.
//!
//! Expects three files on the command line: a text file (at least 200
//! lines), a small binary file with NUL bytes and `DE AD BE EF` at offset
//! 0x100, and a huge sparse file (opened last, timed).

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{Context, Event, Key, Modifiers, ViewportCommand};
use myedit_core::LoadState;

use super::e2e::save_bmp;
use super::MyEditApp;

pub struct ViewsE2e {
    dir: PathBuf,
    step: u32,
    at: Instant,
    started: Instant,
    log: String,
    failed: bool,
    /// Offset of the passive caret (start of line 5) before typing.
    passive_off: u64,
    original: String,
    text_tab: usize,
    bin_tab: usize,
    big_tab: usize,
}

impl ViewsE2e {
    pub fn from_env() -> Option<ViewsE2e> {
        let dir = std::env::var("MYEDIT_E2E_VIEWS_DIR")
            .ok()
            .filter(|v| !v.is_empty())?;
        Some(ViewsE2e {
            dir: PathBuf::from(dir),
            step: 0,
            at: Instant::now(),
            started: Instant::now(),
            log: String::new(),
            failed: false,
            passive_off: 0,
            original: String::new(),
            text_tab: 0,
            bin_tab: 1,
            big_tab: 2,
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
}

/// Keys and text reach only the focused widget: input is added once the
/// window counts as focused and a text or hex view of the active tab holds
/// the keyboard (a state condition, not a delay).
fn view_has_keyboard(ctx: &Context) -> bool {
    ctx.input(|i| i.focused)
        && ctx.memory(|m| {
            (0..crate::editor::Editor::PANES).any(|p| {
                m.has_focus(crate::editor::Editor::pane_id(p))
                    || m.has_focus(crate::hexview::HexView::id(p))
            })
        })
}

fn key(k: Key, modifiers: Modifiers) -> Event {
    Event::Key {
        key: k,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

impl MyEditApp {
    fn e2e_shot(&self, ctx: &Context, dir: &std::path::Path, name: &str) {
        let path = dir.join(name);
        ctx.request_screenshot(move |img| save_bmp(path, &img));
    }

    /// Called at the start of each frame, before the shortcut dispatcher.
    pub(super) fn views_e2e_step(&mut self, ctx: &Context) {
        let Some(mut e) = self.views_e2e.take() else {
            return;
        };
        ctx.request_repaint_after(Duration::from_millis(30));
        let push = |ev: Event| ctx.input_mut(|i| i.events.push(ev));
        let ready = view_has_keyboard(ctx);
        if e.step < 90 && e.started.elapsed() > Duration::from_secs(150) {
            e.check(
                false,
                format!("timeout at step {} (keyboard in a view: {ready})", e.step),
            );
            e.step = 90;
        }
        match e.step {
            // The three files are open; the huge one was opened last.
            0 => {
                let ready = self.tabs.len() == 3
                    && self
                        .tabs
                        .iter()
                        .take(2)
                        .all(|t| matches!(t.doc.load_state(), LoadState::Ready));
                if ready && e.waited(500) {
                    let big = &self.tabs[e.big_tab];
                    e.check(
                        big.doc.is_binary() && big.view.hex.is_some(),
                        format!(
                            "huge sparse file ({} bytes) opened as binary in the hex view, all files ready after {:?}",
                            big.doc.byte_len(),
                            e.started.elapsed()
                        ),
                    );
                    let bin = &self.tabs[e.bin_tab];
                    e.check(
                        bin.doc.is_binary() && bin.view.hex.is_some(),
                        "file with NUL bytes opened as binary in the hex view",
                    );
                    let txt = &self.tabs[e.text_tab];
                    e.check(
                        !txt.doc.is_binary() && txt.view.hex.is_none(),
                        "text file opened as text",
                    );
                    self.active = e.big_tab;
                    self.on_tab_switch();
                    e.next();
                } else if e.started.elapsed() > Duration::from_secs(60) {
                    e.check(false, "files did not load in 60 s");
                    e.step = 90;
                }
            }
            1 if e.waited(600) => {
                // The huge file: jump to its end and read the last row.
                let t = &mut self.tabs[e.big_tab];
                let len = t.doc.byte_len();
                if let Some(h) = &mut t.view.hex {
                    h.goto(&t.doc, len - 1);
                }
                e.check(
                    &*t.doc.bytes(len - 4..len) == b"TAIL",
                    "last bytes of the huge file readable",
                );
                self.e2e_shot(ctx, &e.dir, "big.bmp");
                e.next();
            }
            // Split the text file vertically.
            2 if e.waited(600) => {
                self.active = e.text_tab;
                self.on_tab_switch();
                e.original = self.e2e_text(e.text_tab);
                let r = self.run_command(ctx, "window.split_vertical");
                let t = &mut self.tabs[e.text_tab];
                e.check(
                    r.is_ok() && t.view.split.as_ref().is_some_and(|s| s.vertical),
                    format!("window.split_vertical -> {r:?}"),
                );
                let off = t.doc.offset_of_line(4).unwrap_or(0);
                e.passive_off = off;
                if let Some(s) = &mut t.view.split {
                    s.other.set_caret(&mut t.doc, off, false);
                }
                t.ed.set_caret(&mut t.doc, 0, false);
                self.focus_editor = true;
                e.next();
            }
            // Type in the active pane.
            3 if e.waited(400) && ready => {
                push(Event::Text("ABC".into()));
                e.next();
            }
            4 if e.waited(400) => {
                let text = self.e2e_text(e.text_tab);
                e.check(text.starts_with("ABC"), "typed ABC in the active pane");
                let t = &self.tabs[e.text_tab];
                let pc = t.view.split.as_ref().map(|s| s.other.caret());
                e.check(
                    pc == Some(e.passive_off + 3),
                    format!(
                        "passive pane caret followed the edit: {pc:?} (expected {})",
                        e.passive_off + 3
                    ),
                );
                self.e2e_shot(ctx, &e.dir, "split.bmp");
                e.next();
            }
            // F6: the other pane becomes active.
            5 if e.waited(500) && ready => {
                push(key(Key::F6, Modifiers::NONE));
                e.next();
            }
            6 if e.waited(400) && ready => {
                let t = &self.tabs[e.text_tab];
                let second = t.view.split.as_ref().is_some_and(|s| s.active_second);
                e.check(
                    second && t.ed.caret() == e.passive_off + 3,
                    format!(
                        "F6 switched panes (active second: {second}, caret {})",
                        t.ed.caret()
                    ),
                );
                push(Event::Text("Z".into()));
                e.next();
            }
            7 if e.waited(400) && ready => {
                let t = &self.tabs[e.text_tab];
                let at = e.passive_off + 3;
                let z = t.doc.text(at..at + 1).into_owned();
                let first = t.view.split.as_ref().map(|s| s.other.caret());
                e.check(
                    z == "Z" && first == Some(3),
                    format!("typed Z in the second pane ({z:?}); first pane caret {first:?}"),
                );
                // Undo both edits through the shortcut (edit.undo).
                push(key(Key::Z, Modifiers::COMMAND));
                push(key(Key::Z, Modifiers::COMMAND));
                e.next();
            }
            8 if e.waited(500) => {
                let text = self.e2e_text(e.text_tab);
                let t = &self.tabs[e.text_tab];
                e.check(
                    text == e.original && !t.doc.is_dirty(),
                    "Ctrl+Z twice restored the document",
                );
                let first = t.view.split.as_ref().map(|s| s.other.caret());
                e.check(
                    first == Some(0) && t.ed.caret() <= e.passive_off + 1,
                    format!(
                        "carets after undo: first {first:?}, second {}",
                        t.ed.caret()
                    ),
                );
                // Synchronised scrolling.
                let _ = self.run_command(ctx, "window.sync_scroll");
                let t = &mut self.tabs[e.text_tab];
                let (l, x) = t.ed.scroll_pos();
                t.ed.set_scroll_pos(l + 50, x);
                e.next();
            }
            9 if e.waited(400) => {
                let t = &self.tabs[e.text_tab];
                let (al, _) = t.ed.scroll_pos();
                let pl = t.view.split.as_ref().map(|s| s.other.scroll_pos().0);
                e.check(
                    al >= 50 && pl.is_some_and(|p| p >= 50),
                    format!("synchronised scrolling: active top {al}, passive top {pl:?}"),
                );
                let _ = self.run_command(ctx, "window.sync_scroll");
                let r = self.run_command(ctx, "window.unsplit");
                e.check(
                    r.is_ok() && self.tabs[e.text_tab].view.split.is_none(),
                    format!("window.unsplit -> {r:?}"),
                );
                // Tab groups: the text tab to the right group.
                let r = self.run_command(ctx, "window.move_to_other_group");
                e.check(
                    r.is_ok() && self.groups_shown() && self.active_group() == 1,
                    format!("window.move_to_other_group -> {r:?}"),
                );
                let _ = self.run_command(ctx, "window.split_horizontal");
                e.next();
            }
            10 if e.waited(600) => {
                self.e2e_shot(ctx, &e.dir, "groups.bmp");
                e.next();
            }
            11 if e.waited(600) => {
                // F6 with a split goes to the other pane; unsplit, then F6
                // goes to the other group.
                let _ = self.run_command(ctx, "window.unsplit");
                let r = self.run_command(ctx, "window.next_pane");
                e.check(
                    r.is_ok() && self.active_group() == 0,
                    format!("F6 to the other tab group -> {r:?}"),
                );
                let r = self.run_command(ctx, "window.join_groups");
                e.check(
                    r.is_ok() && !self.groups_shown(),
                    format!("window.join_groups -> {r:?}"),
                );
                self.active = e.bin_tab;
                self.on_tab_switch();
                e.next();
            }
            // Hex editing of the binary file.
            12 if e.waited(500) && ready => {
                push(Event::Text("41".into()));
                e.next();
            }
            13 if e.waited(400) && ready => {
                let t = &self.tabs[e.bin_tab];
                let b0 = t.doc.bytes(0..2).into_owned();
                e.check(
                    b0[0] == 0x41 && b0[1] == 0x00,
                    format!("hex typing 41 -> {b0:02X?}"),
                );
                // Insert mode, text column: insert "Hi" at offset 1.
                let t = &mut self.tabs[e.bin_tab];
                if let Some(h) = &mut t.view.hex {
                    h.insert = true;
                    h.column = crate::hexview::Column::Text;
                }
                push(Event::Text("Hi".into()));
                e.next();
            }
            14 if e.waited(400) => {
                let t = &self.tabs[e.bin_tab];
                let b = t.doc.bytes(0..4).into_owned();
                e.check(
                    b == [0x41, b'H', b'i', 0x00],
                    format!("insert in the text column -> {b:02X?}"),
                );
                self.e2e_shot(ctx, &e.dir, "hex.bmp");
                e.next();
            }
            15 if e.waited(500) && ready => {
                // Undo: "Hi" (one step) and the two nibbles (one each).
                for _ in 0..3 {
                    push(key(Key::Z, Modifiers::COMMAND));
                }
                e.next();
            }
            16 if e.waited(400) => {
                let t = &mut self.tabs[e.bin_tab];
                let b = t.doc.bytes(0..2).into_owned();
                e.check(
                    b[0] != 0x41 && !t.doc.is_dirty(),
                    format!("hex undo restored the file -> {b:02X?}"),
                );
                if let Some(h) = &mut t.view.hex {
                    h.insert = false;
                    h.column = crate::hexview::Column::Hex;
                    h.goto(&t.doc, 0);
                    h.start_find(&mut t.doc, vec![Some(0xDE), None, Some(0xBE), Some(0xEF)]);
                }
                e.next();
            }
            17 if e.waited(500) => {
                let t = &self.tabs[e.bin_tab];
                let sel = t.view.hex.as_ref().map(|h| h.selection());
                e.check(
                    sel == Some(0x100..0x104),
                    format!("find bytes DE AD BE EF -> {sel:?}"),
                );
                let off = crate::hexview::parse_offset("0x20", 0);
                let copied = t
                    .view
                    .hex
                    .as_ref()
                    .and_then(|h| h.selection_text(&t.doc, crate::hexview::Column::Hex));
                e.check(
                    off == Some(32) && copied.as_deref() == Some("DE AD BE EF"),
                    format!("go to offset parse {off:?}, copy as hex {copied:?}"),
                );
                // Back to text and to hex with the command.
                let r1 = self.run_command(ctx, "view.hex");
                let r2 = self.run_command(ctx, "view.hex");
                e.check(
                    r1.is_ok() && r2.is_ok() && self.tabs[e.bin_tab].view.hex.is_some(),
                    "view.hex toggles the hex view",
                );
                // Split hex view: two hex panes of the same bytes.
                let r = self.run_command(ctx, "window.split_vertical");
                e.check(r.is_ok(), format!("split the hex view -> {r:?}"));
                e.next();
            }
            18 if e.waited(500) => {
                let t = &self.tabs[e.bin_tab];
                let two = t.view.split.as_ref().is_some_and(|s| s.hex_other.is_some());
                e.check(two, "split hex view shows a second hex pane");
                let r = self.run_command(ctx, "window.next_pane");
                e.check(r.is_ok(), format!("F6 to the other hex pane -> {r:?}"));
                e.next();
            }
            19 if e.waited(400) => {
                let t = &self.tabs[e.bin_tab];
                let sw = t.view.split.as_ref().is_some_and(|s| s.active_second);
                e.check(sw, "the second hex pane is active");
                let _ = self.run_command(ctx, "window.unsplit");
                e.step = 90;
            }
            90 if e.waited(500) => {
                e.log += if e.failed {
                    "RESULT: FAIL\n"
                } else {
                    "RESULT: OK\n"
                };
                let _ = fs::create_dir_all(&e.dir);
                let _ = fs::write(e.dir.join("views_log.txt"), &e.log);
                ctx.send_viewport_cmd(ViewportCommand::Close);
                e.next();
            }
            _ => {}
        }
        self.views_e2e = Some(e);
    }
}
