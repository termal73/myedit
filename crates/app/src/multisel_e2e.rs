//! Test-only automation of multiple selections (cargo feature `e2e`, off by
//! default): drives the editor's own commands from inside the app on a
//! synthetic text and saves screenshots through egui, without synthetic
//! global input or screen capture.
//!
//! * `MYEDIT_E2E_MULTISEL_DIR`: folder for the `.bmp` screenshots and
//!   `multisel_log.txt` (enables it). Start the app with an empty untitled
//!   document (no file arguments).
//!
//! Steps: carets added below and typed on (`01_carets`), Ctrl+D occurrences
//! replaced (`02_next`), column selection over a tab and a short line typed
//! on (`03_box`), Alt+F3 (`04_all`); each edit is checked and undone in one
//! step, then the inserted sample is undone and the window closes. The log
//! ends with `RESULT: OK` or `RESULT: FAIL`.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{ColorImage, Context, ViewportCommand};
use myedit_core::{Document, LoadState};

use super::multisel::{BoxSel, Sel, Selections};
use super::{Editor, EditorOutput};
use crate::text::normalize_newlines;

const SAMPLE: &str = "alfa beta\nalfa gamma\n\tx alfa\nc\nalfa final\n";

struct Script {
    dir: PathBuf,
    step: u32,
    at: Instant,
    log: String,
    ok: bool,
}

static STATE: Mutex<Option<Option<Script>>> = Mutex::new(None);

fn save_bmp(path: PathBuf, img: &Arc<ColorImage>) {
    let [w, h] = img.size;
    let row = (w * 3).div_ceil(4) * 4;
    let mut out = Vec::with_capacity(54 + row * h);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((54 + row * h) as u32).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&[0; 24]);
    for y in (0..h).rev() {
        let start = out.len();
        for x in 0..w {
            let c = img.pixels[y * w + x];
            out.extend_from_slice(&[c.b(), c.g(), c.r()]);
        }
        out.resize(start + row, 0);
    }
    if let Ok(mut f) = fs::File::create(path) {
        let _ = f.write_all(&out);
    }
}

impl Script {
    fn check(&mut self, what: &str, ok: bool, detail: String) {
        self.ok &= ok;
        self.log += &format!("{} {what}: {detail}\n", if ok { "OK  " } else { "FAIL" });
    }

    fn shot(&self, ctx: &Context, name: &str) {
        let path = self.dir.join(format!("{name}.bmp"));
        ctx.request_screenshot(move |img| save_bmp(path, &img));
    }

    fn next(&mut self) {
        self.step += 1;
        self.at = Instant::now();
    }
}

fn all(doc: &Document) -> String {
    doc.text(0..doc.byte_len()).into_owned()
}

/// Runs one step of the script (called every frame by the editor).
pub(super) fn step(ed: &mut Editor, ctx: &Context, doc: &mut Document, out: &mut EditorOutput) {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = guard.get_or_insert_with(|| {
        std::env::var_os("MYEDIT_E2E_MULTISEL_DIR").map(|d| Script {
            dir: PathBuf::from(d),
            step: 0,
            at: Instant::now(),
            log: String::new(),
            ok: true,
        })
    });
    let Some(s) = st else { return };
    ctx.request_repaint_after(Duration::from_millis(30));
    if s.at.elapsed() < Duration::from_millis(400) {
        return;
    }
    let now = ctx.input(|i| i.time);
    let sample = normalize_newlines(SAMPLE, doc.newline());
    let nl = doc.newline().to_owned();
    match s.step {
        0 => {
            if !matches!(doc.load_state(), LoadState::Ready) {
                return;
            }
            let fresh = doc.byte_len() == 0 && !doc.can_undo();
            s.check(
                "documento vacío",
                fresh,
                format!("{} bytes", doc.byte_len()),
            );
            ed.paste(doc, SAMPLE, out);
            s.check(
                "texto de ejemplo",
                all(doc) == sample,
                format!("{:?}", all(doc)),
            );
            s.next();
        }
        1 => {
            ed.set_caret(doc, 0, false);
            ed.add_caret_vertical(doc, 1, out);
            ed.add_caret_vertical(doc, 1, out);
            let n = ed.selection_count();
            ed.type_text(doc, "> ", now, out);
            let text = all(doc);
            let ok = n == 3
                && text.lines().take(3).all(|l| l.starts_with("> "))
                && !text.lines().nth(3).unwrap_or("").starts_with("> ");
            s.check(
                "Ctrl+Alt+Abajo x2 y escribir",
                ok,
                format!("{n} cursores, {text:?}"),
            );
            s.shot(ctx, "01_carets");
            s.next();
        }
        2 => {
            ed.undo(doc, out);
            s.check(
                "deshacer en un paso",
                all(doc) == sample,
                format!("{:?}", all(doc)),
            );
            ed.set_caret(doc, 1, false);
            for _ in 0..4 {
                ed.add_next_occurrence(ctx, doc, out);
            }
            let n = ed.selection_count();
            ed.type_text(doc, "ALFA", now + 5.0, out);
            let text = all(doc);
            let ok = n == 4 && text.matches("ALFA").count() == 4 && !text.contains("alfa");
            s.check(
                "Ctrl+D x4 y reemplazar",
                ok,
                format!("{n} selecciones, {text:?}"),
            );
            s.shot(ctx, "02_next");
            s.next();
        }
        3 => {
            ed.undo(doc, out);
            s.check("deshacer coincidencias", all(doc) == sample, String::new());
            let b = BoxSel {
                anchor_line: 0,
                anchor_col: 2,
                head_line: 4,
                head_col: 2,
            };
            ed.set_box(doc, b, out);
            let n = ed.selection_count();
            let pads: Vec<u32> = ed.sels.as_slice().iter().map(|x| x.pad).collect();
            ed.type_text(doc, "#", now + 10.0, out);
            let text = all(doc);
            let want = [
                "al#fa beta",
                "al#fa gamma",
                "\t#x alfa",
                "c #",
                "al#fa final",
            ];
            let ok = n == 5 && text.lines().zip(want).all(|(a, b)| a == b);
            s.check(
                "columna con tabulador y línea corta",
                ok,
                format!("{n} líneas, relleno {pads:?}, {text:?}"),
            );
            s.shot(ctx, "03_box");
            s.next();
        }
        4 => {
            ed.undo(doc, out);
            s.check("deshacer columna", all(doc) == sample, String::new());
            // Alt+Shift+Right on a box, then copy as lines.
            ed.set_caret(doc, 0, false);
            ed.box_extend(doc, 1, 0, out);
            ed.box_extend(doc, 0, 1, out);
            ed.box_extend(doc, 0, 1, out);
            let copied = ed.joined_text(doc).unwrap_or_default();
            s.check(
                "copia de columna",
                copied == format!("al{nl}al"),
                format!("{copied:?}"),
            );
            ed.collapse_selections();
            ed.set_caret(doc, 0, false);
            ed.select_all_occurrences(ctx, doc, out);
            s.next();
        }
        5 => {
            if ed.occ.is_some() {
                return;
            }
            let n = ed.selection_count();
            s.check("Alt+F3", n == 4, format!("{n} selecciones"));
            s.shot(ctx, "04_all");
            s.next();
        }
        6 => {
            ed.collapse_selections();
            // Distribution paste into 2 carets.
            ed.sels = Selections::from_vec(vec![Sel::caret(0), Sel::caret(9 + nl.len() as u64)], 0);
            ed.paste(doc, "1\n2\n", out);
            let text = all(doc);
            let ok = text.starts_with("1alfa") && text.lines().nth(1) == Some("2alfa gamma");
            s.check("pegar una línea por cursor", ok, format!("{text:?}"));
            ed.undo(doc, out);
            while doc.can_undo() {
                ed.undo(doc, out);
            }
            s.check(
                "todo deshecho",
                doc.byte_len() == 0 && !doc.is_dirty(),
                String::new(),
            );
            s.log += if s.ok {
                "RESULT: OK\n"
            } else {
                "RESULT: FAIL\n"
            };
            let _ = fs::write(s.dir.join("multisel_log.txt"), &s.log);
            ctx.send_viewport_cmd(ViewportCommand::Close);
            s.next();
        }
        _ => {}
    }
}
