//! Macro recording: what the user does in the editor becomes an
//! EmEditor-style `.jsee` script that replays it.
//!
//! * typed text, Enter, Backspace, Delete, paste, cut and copy;
//! * caret moves (arrows, Home/End, Page Up/Down, Ctrl+Home/End);
//! * commands of the registry (`editor.ExecuteCommandByID`, with the
//!   EmEditor id when there is one);
//! * find and replace from the find bar (`selection.Find` / `Replace`).
//!
//! Exact replay: before the editor handles a frame's keys, the recorder
//! predicts with the object model's own movement rules ([`model::nav`])
//! where the caret will land; when the editor put it elsewhere (word wrap,
//! a mouse click, several selections) the script gets the actual position
//! (`SetAnchorPoint` / `SetActivePoint`), so replaying always ends where
//! the user did.

use std::path::Path;

use eframe::egui::{Event, ImeEvent, Key, Modifiers};
use myedit_core::Document;

use super::eeids;
use super::model::{self, Goal, Nav};
use crate::editor::Editor;
use crate::text::normalize_newlines;

/// Commands not recorded: macro commands themselves, dialogs (their
/// result is recorded instead: find, replace, open...), the paste command
/// (the pasted text is recorded).
fn skipped(id: &str) -> bool {
    id.starts_with("macro.")
        || id.starts_with("help.")
        || matches!(
            id,
            "edit.paste"
                | "tools.command_palette"
                | "tools.keybindings"
                | "file.open"
                | "file.save_as"
                | "search.find"
                | "search.replace"
                | "search.find_next"
                | "search.find_prev"
                | "search.close_find_bar"
                | "grep.find"
                | "grep.replace"
                | "edit.escape"
        )
}

/// A JavaScript string literal.
pub fn js_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

/// Search options of the find bar.
#[derive(Clone, Debug, Default)]
pub struct FindOpts {
    pub regex: bool,
    pub match_case: bool,
    pub whole_word: bool,
}

impl FindOpts {
    fn flags(&self) -> Vec<&'static str> {
        let mut f = Vec::new();
        if self.match_case {
            f.push("eeFindReplaceCase");
        }
        if self.whole_word {
            f.push("eeFindReplaceOnlyWord");
        }
        if self.regex {
            f.push("eeFindReplaceRegExp");
        }
        f
    }
}

fn join(flags: Vec<&'static str>) -> String {
    if flags.is_empty() {
        "0".into()
    } else {
        flags.join(" | ")
    }
}

/// The find bar's replacement (regex crate syntax: `$1`, no escapes) in
/// EmEditor syntax (a backslash must be doubled).
fn replacement_text(r: &str, regex: bool) -> String {
    if regex {
        r.replace('\\', "\\\\")
    } else {
        r.to_string()
    }
}

#[derive(Default)]
pub struct Recorder {
    lines: Vec<String>,
    /// Typed text not written yet (consecutive keys form one statement).
    text: String,
    /// Selection `(anchor, head)` expected after this frame, if it could
    /// be predicted; `None` with `moved`: unpredictable.
    predicted: Option<(u64, u64)>,
    /// A key moved the caret or edited this frame.
    moved: bool,
    /// The document was edited this frame (later moves are unpredictable).
    edited: bool,
    /// A command, find or replace ran this frame: it explains changes.
    explained: bool,
    /// A find job started: its selection change shows up later.
    expect_jump: bool,
    goal: Goal,
    /// Tab and selection after the last frame.
    last: Option<(u64, u64, u64)>,
    /// Problems that may make the replay differ (written as comments).
    pub warnings: u32,
}

impl Recorder {
    pub fn new() -> Recorder {
        Recorder::default()
    }

    fn flush(&mut self) {
        if !self.text.is_empty() {
            let t = std::mem::take(&mut self.text);
            self.lines
                .push(format!("document.selection.Text = {};", js_str(&t)));
        }
    }

    fn emit(&mut self, line: String) {
        self.flush();
        self.lines.push(line);
    }

    /// Emits a selection call, merging repeats (`CharLeft(false, 3)`).
    fn emit_nav(&mut self, method: &str, extend: bool) {
        self.flush();
        let prefix = format!("document.selection.{method}({extend}, ");
        if let Some(last) = self.lines.last_mut() {
            if let Some(rest) = last.strip_prefix(&prefix) {
                if let Some(n) = rest.strip_suffix(");").and_then(|n| n.parse::<u64>().ok()) {
                    *last = format!("{prefix}{});", n + 1);
                    return;
                }
            }
        }
        self.lines.push(format!("{prefix}1);"));
    }

    fn warn(&mut self, what: &str) {
        self.warnings += 1;
        self.emit(format!("// Aviso: {what}"));
    }

    /// Before the editor handles this frame's input (the editor has the
    /// keyboard focus; command shortcuts were already taken out).
    pub fn before_frame(&mut self, events: &[Event], doc: &Document, ed: &Editor) {
        self.moved = false;
        self.edited = false;
        let (mut a, mut h) = (ed.anchor(), ed.caret());
        let mut predictable = true;
        let multi = ed.has_multi();
        for ev in events {
            match ev {
                Event::Text(t) | Event::Ime(ImeEvent::Commit(t)) => {
                    if t.is_empty() {
                        continue;
                    }
                    if ed.overwrite {
                        self.warn("modo sobrescribir: el texto se inserta al reproducir");
                    }
                    self.text += t;
                    let s = a.min(h);
                    a = s + t.len() as u64;
                    h = a;
                    self.edit();
                }
                Event::Paste(t) => {
                    let t = normalize_newlines(t, doc.newline());
                    self.emit(format!("document.selection.Text = {};", js_str(&t)));
                    let s = a.min(h);
                    a = s + t.len() as u64;
                    h = a;
                    self.edit();
                }
                Event::Copy => self.emit("document.selection.Copy();".into()),
                Event::Cut => {
                    if a != h {
                        self.emit("document.selection.Cut();".into());
                        a = a.min(h);
                        h = a;
                        self.edit();
                    }
                }
                Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    if let Some(p) = self.key(*key, *modifiers, doc, (a, h), &mut predictable) {
                        (a, h) = p;
                    }
                }
                _ => {}
            }
        }
        if multi && self.moved {
            self.warn("hay varias selecciones; la macro solo usa la principal");
            predictable = false;
        }
        self.predicted = predictable.then_some((a, h));
    }

    fn edit(&mut self) {
        self.moved = true;
        self.edited = true;
        self.goal = None;
    }

    /// One key: the script line and the predicted selection.
    fn key(
        &mut self,
        key: Key,
        m: Modifiers,
        doc: &Document,
        (a, h): (u64, u64),
        predictable: &mut bool,
    ) -> Option<(u64, u64)> {
        let ctrl = m.command || m.ctrl;
        let ext = m.shift;
        let nav = match key {
            Key::ArrowLeft if ctrl => Some((Nav::WordLeft, "WordLeft")),
            Key::ArrowRight if ctrl => Some((Nav::WordRight, "WordRight")),
            Key::ArrowLeft => Some((Nav::CharLeft, "CharLeft")),
            Key::ArrowRight => Some((Nav::CharRight, "CharRight")),
            Key::ArrowUp if !ctrl => Some((Nav::Vertical(-1), "LineUp")),
            Key::ArrowDown if !ctrl => Some((Nav::Vertical(1), "LineDown")),
            Key::Home if ctrl => Some((Nav::DocStart, "StartOfDocument")),
            Key::End if ctrl => Some((Nav::DocEnd, "EndOfDocument")),
            Key::Home => Some((Nav::Home(true), "StartOfLine")),
            Key::End => Some((Nav::End, "EndOfLine")),
            Key::PageUp | Key::PageDown => None,
            _ => None,
        };
        if m.alt {
            return None;
        }
        if let Some((op, method)) = nav {
            self.moved = true;
            match op {
                Nav::Home(_) => {
                    self.emit(format!(
                        "document.selection.StartOfLine({ext}, eeLineHomeText);"
                    ));
                }
                Nav::End => self.emit(format!(
                    "document.selection.EndOfLine({ext}, eeLineLogical);"
                )),
                Nav::DocStart | Nav::DocEnd => {
                    self.emit(format!("document.selection.{method}({ext});"))
                }
                _ => self.emit_nav(method, ext),
            }
            if self.edited {
                *predictable = false;
            }
            let goal = if matches!(op, Nav::Vertical(_)) {
                self.goal
            } else {
                None
            };
            let (na, nh, g) = model::nav(doc, a, h, op, ext, goal);
            self.goal = g;
            return Some((na, nh));
        }
        match key {
            Key::PageUp | Key::PageDown if !ctrl => {
                self.moved = true;
                *predictable = false;
                let m = if key == Key::PageUp {
                    "PageUp"
                } else {
                    "PageDown"
                };
                self.emit_nav(m, ext);
                None
            }
            Key::Enter if !ctrl => {
                self.emit("document.selection.NewLine();".into());
                *predictable &= !self.edited;
                let s = a.min(h);
                // Newline plus the indentation the editor copies.
                let indent = doc
                    .line_of_offset(s)
                    .and_then(|l| doc.line_range(l))
                    .map(|r| {
                        let i = crate::text::indentation(doc, &r);
                        i.len().min((s - r.start) as usize)
                    })
                    .unwrap_or(0);
                let p = s + doc.newline().len() as u64 + indent as u64;
                self.edit();
                Some((p, p))
            }
            Key::Tab if !ctrl => {
                self.text.push('\t');
                let s = a.min(h) + 1;
                self.edit();
                Some((s, s))
            }
            Key::Backspace | Key::Delete if ext && key == Key::Delete && a != h => {
                self.emit("document.selection.Cut();".into());
                let s = a.min(h);
                self.edit();
                Some((s, s))
            }
            Key::Backspace | Key::Delete => {
                let left = key == Key::Backspace;
                if a == h && ctrl {
                    let w = if left { "WordLeft" } else { "WordRight" };
                    self.emit(format!("document.selection.{w}(true, 1);"));
                    self.emit("document.selection.Delete(1);".into());
                } else if left {
                    self.emit_nav_count("DeleteLeft");
                } else {
                    self.emit_nav_count("Delete");
                }
                *predictable &= !self.edited;
                let p = if a != h {
                    a.min(h)
                } else if left {
                    if ctrl {
                        crate::text::prev_word(doc, h)
                    } else {
                        crate::text::prev_pos(doc, h)
                    }
                } else {
                    h
                };
                self.edit();
                Some((p, p))
            }
            Key::Insert if ctrl => {
                self.emit("document.selection.Copy();".into());
                None
            }
            _ => None,
        }
    }

    /// `Delete(1)` repeated becomes `Delete(n)`.
    fn emit_nav_count(&mut self, method: &str) {
        self.flush();
        let prefix = format!("document.selection.{method}(");
        if let Some(last) = self.lines.last_mut() {
            if let Some(n) = last
                .strip_prefix(&prefix)
                .and_then(|r| r.strip_suffix(");"))
                .and_then(|n| n.parse::<u64>().ok())
            {
                *last = format!("{prefix}{});", n + 1);
                return;
            }
        }
        self.lines.push(format!("{prefix}1);"));
    }

    /// After the editor handled the frame: writes the actual selection
    /// when the script would not reproduce it.
    pub fn after_frame(&mut self, tab: u64, doc: &Document, ed: &Editor) {
        let now = (tab, ed.anchor(), ed.caret());
        // Another tab: its selection is whatever it was (tab switches are
        // recorded as commands).
        let changed = self
            .last
            .is_some_and(|l| l.0 == tab && (l.1, l.2) != (now.1, now.2));
        let fix = if self.moved {
            self.predicted != Some((now.1, now.2))
        } else if self.explained {
            false
        } else if changed && self.expect_jump {
            self.expect_jump = false;
            false
        } else {
            // Mouse clicks, drags, double clicks, jumps from panels.
            changed
        };
        if fix {
            self.point(doc, now.1, now.2);
        }
        self.last = Some(now);
        self.moved = false;
        self.edited = false;
        self.explained = false;
    }

    /// `SetAnchorPoint` + `SetActivePoint` for `anchor..head`.
    fn point(&mut self, doc: &Document, anchor: u64, head: u64) {
        let xy = |off: u64| -> Option<(u64, u64)> {
            let l = doc.line_of_offset(off)?;
            let s = doc.offset_of_line(l)?;
            Some((crate::text::count_chars(doc, s..off) + 1, l + 1))
        };
        let (Some((ax, ay)), Some((hx, hy))) = (xy(anchor), xy(head)) else {
            return;
        };
        self.goal = None;
        if anchor == head {
            self.emit(format!(
                "document.selection.SetActivePoint(eePosLogical, {hx}, {hy}, false);"
            ));
        } else {
            self.emit(format!(
                "document.selection.SetAnchorPoint(eePosLogical, {ax}, {ay});"
            ));
            self.emit(format!(
                "document.selection.SetActivePoint(eePosLogical, {hx}, {hy}, true);"
            ));
        }
    }

    /// A registry command ran (shortcut, menu, palette).
    pub fn command(&mut self, id: &str) {
        if skipped(id) {
            return;
        }
        self.explained = true;
        self.goal = None;
        match id {
            "edit.copy" => self.emit("document.selection.Copy();".into()),
            "edit.cut" => self.emit("document.selection.Cut();".into()),
            "edit.undo" => self.emit("document.Undo();".into()),
            "edit.redo" => self.emit("document.Redo();".into()),
            "edit.select_all" => self.emit("document.selection.SelectAll();".into()),
            _ => match eeids::id_of_command(id) {
                Some(n) => self.emit(format!("editor.ExecuteCommandByID({n});  // {id}")),
                None => self.emit(format!("editor.ExecuteCommandByID({});", js_str(id))),
            },
        }
    }

    /// "Buscar siguiente / anterior" with the find bar's options (the app
    /// always wraps around).
    pub fn find(&mut self, query: &str, o: &FindOpts, backwards: bool) {
        let mut f = o.flags();
        f.insert(
            0,
            if backwards {
                "eeFindPrevious"
            } else {
                "eeFindNext"
            },
        );
        f.push("eeFindAround");
        self.emit(format!(
            "document.selection.Find({}, {});",
            js_str(query),
            join(f)
        ));
        self.explained = true;
        self.expect_jump = true;
    }

    /// "Reemplazar" replaced the selected match (the find that follows is
    /// recorded by [`find`](Self::find)).
    pub fn replace_selection(&mut self, query: &str, replacement: &str, o: &FindOpts) {
        self.emit(format!(
            "document.selection.Replace({}, {}, {});",
            js_str(query),
            js_str(&replacement_text(replacement, o.regex)),
            join(o.flags())
        ));
        self.explained = true;
    }

    /// "Reemplazar todo".
    pub fn replace_all(&mut self, query: &str, replacement: &str, o: &FindOpts) {
        let mut f = o.flags();
        f.push("eeReplaceAll");
        self.emit(format!(
            "document.selection.Replace({}, {}, {});",
            js_str(query),
            js_str(&replacement_text(replacement, o.regex)),
            join(f)
        ));
        self.explained = true;
        self.expect_jump = true;
    }

    /// Number of statements so far.
    pub fn len(&self) -> usize {
        self.lines.len() + usize::from(!self.text.is_empty())
    }

    /// The script.
    pub fn finish(mut self) -> String {
        self.flush();
        let mut out = String::from("// Macro grabada con My Edit\n");
        if self.warnings > 0 {
            out += &format!(
                "// {} aviso(s): revisa los comentarios «Aviso» antes de reutilizarla.\n",
                self.warnings
            );
        }
        for l in &self.lines {
            out += l;
            out.push('\n');
        }
        out
    }
}

/// Saves a recorded script (UTF-8, no BOM).
pub fn save(path: &Path, script: &str) -> Result<(), String> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    std::fs::write(path, script)
        .map_err(|e| format!("No se pudo guardar «{}»: {e}", path.display()))
}
