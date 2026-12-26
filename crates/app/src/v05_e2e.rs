//! Combined 0.5.0 e2e (cargo feature `e2e`, never in release builds): the
//! four 0.5.0 features working together on one document. Everything
//! happens inside the app (commands, editor calls): no global input, no
//! screen capture (screenshots come from egui).
//!
//! * `MYEDIT_E2E_V05_DIR`: output folder (enables it): `v05_log_<fase>.txt`
//!   with `OK` / `FAIL` lines and `RESULT: OK|FAIL`, then closes the window.
//! * `MYEDIT_E2E_V05_PHASE`: `1` (default): a synthetic Rust file is open;
//!   check highlighting, fold a block, filter, split, edit in pane 2,
//!   bookmark, close with hot exit. `2` (next start, same profile): the
//!   unsaved edit, the bookmark, the fold and the split come back.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{Context, ViewportCommand};
use myedit_core::LoadState;

use super::e2e::save_bmp;
use super::MyEditApp;
use crate::editor::EditorOutput;
use crate::highlight::{language_index, Kind};
use crate::linefilter::Condition;

/// Text typed in pane 2 (at the start of the file).
pub const EDIT: &str = "// editado en el panel 2\n";
/// Functions in the synthetic file (`fn f0` .. `fn f{N-1}`, 4 lines each).
pub const FUNCS: u64 = 60;

pub struct V05E2e {
    dir: PathBuf,
    phase: String,
    step: u32,
    at: Instant,
    started: Instant,
    log: String,
    failed: bool,
}

impl V05E2e {
    pub fn from_env() -> Option<V05E2e> {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        Some(V05E2e {
            dir: PathBuf::from(var("MYEDIT_E2E_V05_DIR")?),
            phase: var("MYEDIT_E2E_V05_PHASE").unwrap_or_else(|| "1".into()),
            step: 0,
            at: Instant::now(),
            started: Instant::now(),
            log: String::new(),
            failed: false,
        })
    }

    fn check(&mut self, ok: bool, what: impl Into<String>) {
        self.log += &format!("{} {}\n", if ok { "OK  " } else { "FAIL" }, what.into());
        self.failed |= !ok;
    }

    fn next(&mut self) {
        self.step += 1;
        self.at = Instant::now();
    }

    fn waited(&self, ms: u64) -> bool {
        self.at.elapsed() >= Duration::from_millis(ms)
    }

    fn shot(&self, ctx: &Context, name: &str) {
        let path = self.dir.join(format!("v05_{}_{name}.bmp", self.phase));
        ctx.request_screenshot(move |img| save_bmp(path, &img));
    }

    fn finish(&mut self, ctx: &Context) {
        self.log += &format!("RESULT: {}\n", if self.failed { "FAIL" } else { "OK" });
        let _ = std::fs::write(
            self.dir.join(format!("v05_log_{}.txt", self.phase)),
            &self.log,
        );
        // Phase 1 closes with unsaved changes: hot exit keeps them.
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }
}

/// Header line of `fn f{i}` (after `lead` lines inserted at the start).
fn header(i: u64, lead: u64) -> u64 {
    1 + lead + i * 4
}

impl MyEditApp {
    /// Whether line `line` of editor pane `ed` has keyword tokens.
    fn v05_keywords(ed: &crate::editor::Editor, doc: &myedit_core::Document, line: u64) -> bool {
        let Some(start) = doc.offset_of_line(line) else {
            return false;
        };
        ed.display
            .hl
            .spans(line, start)
            .iter()
            .any(|s| s.kind == Kind::Keyword)
    }

    fn v05_loaded(&self) -> bool {
        self.tabs.iter().all(|t| {
            matches!(t.doc.load_state(), LoadState::Ready)
                && t.doc.line_count().complete
                && t.ws.pending.is_none()
                && t.ws.restore.is_none()
        })
    }

    /// Called at the start of each frame, before the shortcut dispatcher.
    pub(super) fn v05_e2e_step(&mut self, ctx: &Context) {
        let Some(mut e) = self.v05_e2e.take() else {
            return;
        };
        ctx.request_repaint_after(Duration::from_millis(30));
        if e.started.elapsed() > Duration::from_secs(90) {
            e.check(false, format!("timeout at step {}", e.step));
            e.finish(ctx);
            return;
        }
        if e.phase == "2" {
            self.v05_phase2(ctx, &mut e);
        } else {
            self.v05_phase1(ctx, &mut e);
        }
        if e.step != u32::MAX {
            self.v05_e2e = Some(e);
        }
    }

    fn v05_phase1(&mut self, ctx: &Context, e: &mut V05E2e) {
        let rust = language_index("rust");
        match e.step {
            // 1. The synthetic Rust file is open and loaded.
            0 if self.v05_loaded() && e.waited(600) => {
                let t = &self.tabs[self.active];
                let n = t.doc.line_count().known;
                e.check(
                    n == 1 + FUNCS * 4 + 1,
                    format!("synthetic Rust file: {n} lines"),
                );
                e.next();
            }
            // 2. Highlighting is active (shown at least one frame).
            1 if e.waited(300) => {
                let t = &self.tabs[self.active];
                let lang = t.ed.display.hl.language();
                e.check(
                    Some(lang) == rust,
                    format!("language detected: {lang} (rust {rust:?})"),
                );
                let kw = Self::v05_keywords(&t.ed, &t.doc, header(0, 0));
                e.check(kw, "keywords highlighted on `fn f0`");
                e.shot(ctx, "01_highlight");
                // 3. Fold the block of f1.
                let l = header(1, 0);
                let t = &mut self.tabs[self.active];
                if let Some(off) = t.doc.offset_of_line(l) {
                    t.ed.set_caret(&mut t.doc, off, false);
                }
                let r = self.run_command(ctx, "fold.toggle");
                e.check(r.is_ok(), format!("fold.toggle {r:?}"));
                e.next();
            }
            2 if e.waited(500) => {
                let t = &self.tabs[self.active];
                let folded = t.ed.lines.is_folded(header(1, 0));
                let vis = t.ed.lines.proj.visible_lines(t.doc.line_count().known);
                // The body is hidden; the closing brace stays visible.
                e.check(
                    folded && vis == t.doc.line_count().known - 2,
                    format!("block f1 folded: {folded}, {vis} visible rows"),
                );
                // 4. Filter the lines with "fn ".
                self.lines.spec.conds = vec![Condition {
                    text: "fn ".into(),
                    ..Condition::default()
                }];
                self.apply_filter();
                e.next();
            }
            3 if self.tabs[self.active]
                .ed
                .lines
                .filter
                .as_ref()
                .is_some_and(|f| f.done)
                && e.waited(300) =>
            {
                let t = &self.tabs[self.active];
                let vis = t.ed.lines.proj.visible_lines(t.doc.line_count().known);
                e.check(vis == FUNCS, format!("filter «fn »: {vis} visible rows"));
                // Highlighting through the row list: rows jump over the
                // hidden lines and are still lexed.
                let row5 = t.ed.lines.proj.line_of_row(5);
                e.check(
                    row5 == Some(header(5, 0)),
                    format!("row 5 is line {row5:?}"),
                );
                e.shot(ctx, "02_fold_filter");
                e.next();
            }
            4 if e.waited(400) => {
                let t = &self.tabs[self.active];
                let kw = Self::v05_keywords(&t.ed, &t.doc, header(5, 0));
                e.check(kw, "keywords highlighted on a filtered row (f5)");
                // 5. Split: the new pane has its own projection.
                self.split_active(true);
                e.next();
            }
            5 if e.waited(400) => {
                let t = &self.tabs[self.active];
                let split = t.view.split.is_some();
                e.check(split, "split window");
                // Pane 2 (passive): no filter, no fold.
                let other_identity = t
                    .view
                    .split
                    .as_ref()
                    .is_some_and(|s| s.other.lines.proj.is_identity());
                e.check(other_identity, "pane 2 shows every line (own projection)");
                // F6: pane 2 gets the keyboard (it becomes `tab.ed`).
                self.next_pane();
                e.next();
            }
            // 6. Edit in pane 2.
            6 if e.waited(400) => {
                let t = &mut self.tabs[self.active];
                let pane2 = t.ed.lines.proj.is_identity()
                    && t.view.split.as_ref().is_some_and(|s| s.active_second);
                e.check(pane2, "pane 2 is the active one");
                let kw = Self::v05_keywords(&t.ed, &t.doc, header(0, 0));
                e.check(kw, "pane 2 highlights too");
                t.ed.set_caret(&mut t.doc, 0, false);
                let mut out = EditorOutput::default();
                t.ed.paste(&mut t.doc, EDIT, &mut out);
                e.next();
            }
            7 if e.waited(500) => {
                let t = &self.tabs[self.active];
                let first = t.doc.line(0).map(|l| l.into_owned());
                e.check(
                    first.as_deref() == Some(EDIT.trim_end()),
                    format!("edited in pane 2: first line {first:?}"),
                );
                // Pane 1 followed: its fold moved down one line, its filter
                // shows the same functions.
                let (moved, vis) = t.view.split.as_ref().map_or((false, 0), |s| {
                    (
                        s.other.lines.is_folded(header(1, 1)),
                        s.other.lines.proj.visible_lines(t.doc.line_count().known),
                    )
                });
                e.check(moved, "pane 1's fold followed the edit (f1 one line down)");
                // The inserted line is shown (filters show new lines).
                e.check(
                    vis == FUNCS + 1,
                    format!("pane 1's filter: {vis} visible rows"),
                );
                // 7. Bookmark the header of f3.
                self.toggle_bookmark_line(header(3, 1));
                let t = &self.tabs[self.active];
                let n = t.bookmarks.save(&t.doc).len();
                e.check(n == 1, format!("bookmark set ({n})"));
                e.shot(ctx, "03_split_edit");
                e.next();
            }
            // 8. Close with hot exit (the edit is not saved).
            8 if e.waited(500) => {
                e.check(self.tabs[self.active].doc.is_dirty(), "unsaved edit");
                e.check(self.hot_exit(), "hot exit on (default)");
                e.step = u32::MAX;
                e.finish(ctx);
            }
            _ => {}
        }
    }

    fn v05_phase2(&mut self, ctx: &Context, e: &mut V05E2e) {
        match e.step {
            // 9. Restarted: wait for the session (recovered changes,
            // bookmarks, folds, split) to be applied.
            0 if self.v05_loaded() && e.waited(800) => {
                let t = &self.tabs[self.active];
                let first = t.doc.line(0).map(|l| l.into_owned());
                // 10. Content, bookmark and fold are back.
                e.check(
                    first.as_deref() == Some(EDIT.trim_end()) && t.doc.is_dirty(),
                    format!("unsaved edit restored: first line {first:?}"),
                );
                let bm = t.bookmarks.save(&t.doc);
                e.check(
                    bm.len() == 1 && bm[0].line == header(3, 1),
                    format!("bookmark restored: {bm:?}"),
                );
                let split = t.view.split.as_ref();
                e.check(split.is_some(), "split restored");
                let folded = split.is_some_and(|s| s.other.lines.is_folded(header(1, 1)))
                    || t.ed.lines.is_folded(header(1, 1));
                e.check(folded, "fold restored (f1)");
                e.check(
                    split.is_some_and(|s| s.active_second),
                    "pane 2 still the active one",
                );
                e.next();
            }
            1 if e.waited(500) => {
                let t = &self.tabs[self.active];
                let kw = Self::v05_keywords(&t.ed, &t.doc, header(0, 1));
                e.check(kw, "highlighting after restart");
                e.shot(ctx, "04_restored");
                e.next();
            }
            2 if e.waited(500) => {
                e.step = u32::MAX;
                e.finish(ctx);
            }
            _ => {}
        }
    }
}
