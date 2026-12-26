//! Runs the agent tools (agent_tools.rs) against the app: the built-in
//! agent and the MCP server both end up here, on the UI thread.
//!
//! Child module of `app` so it can use the tabs directly. Every tool is
//! bounded (documents can be many GB): reads are capped, searches and data
//! queries run in a worker and the agent waits for them, every edit is one
//! undo step, read-only / loading guards are respected, and destructive
//! actions return [`ToolExec::Approval`] until the user approves them.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, TryRecvError};
use std::sync::Arc;

use eframe::egui::Context;
use myedit_ai::agent::ToolOutput;
use myedit_core::{LoadState, Matcher, SearchMode, SearchQuery};
use serde_json::{json, Value};

use super::MyEditApp;
use crate::agent_tools::{
    language_of, needs_approval, CommandInfo, MAX_QUERY_ROWS, MAX_READ_BYTES, MAX_READ_LINES,
    MAX_SEARCH_RESULTS,
};

/// A tool that waits for background work; polled every frame until it
/// returns the result.
pub(super) type PendingFn = Box<dyn FnMut(&mut MyEditApp) -> Option<ToolOutput>>;

/// What the user is asked before a destructive action.
pub(super) struct Approval {
    pub title: String,
    pub preview: String,
}

pub(super) enum ToolExec {
    Done(ToolOutput),
    Approval(Approval),
    Pending(PendingFn),
}

impl From<ToolOutput> for ToolExec {
    fn from(r: ToolOutput) -> Self {
        ToolExec::Done(r)
    }
}

/// Longest line text returned by `read_document` (the rest is elided).
const MAX_LINE_CHARS: u64 = 2000;
/// Largest text an edit may insert.
const MAX_EDIT_BYTES: usize = 4 << 20;
/// Files compared against the disk in the save preview.
const MAX_DIFF_BYTES: u64 = 2 << 20;

fn opt_u64(input: &Value, k: &str) -> Option<u64> {
    input.get(k).and_then(Value::as_u64)
}

fn eol_label(n: &str) -> &'static str {
    match n {
        "\r\n" => "CRLF",
        "\r" => "CR",
        _ => "LF",
    }
}

impl MyEditApp {
    /// Runs tool `name`; `approved` once the user said yes.
    pub(super) fn agent_tool(
        &mut self,
        ctx: &Context,
        name: &str,
        input: &Value,
        approved: bool,
    ) -> ToolExec {
        match name {
            "get_editor_state" => self.tool_state().into(),
            "read_document" => self.tool_read(input).into(),
            "search_document" => self.tool_search(input),
            "edit_document" => self.tool_edit(input).into(),
            "set_selection" => self.tool_select(input).into(),
            "run_command" => self.tool_command(ctx, input, approved),
            "run_transform" => self.tool_transform(ctx, input, approved),
            "query_data" => self.tool_query(input),
            "list_commands" => self.tool_list_commands(input).into(),
            "activate_tab" => self.tool_activate(input).into(),
            "open_file" => self.tool_open(input, approved),
            "new_document" => self.tool_new(input).into(),
            "save_file" => self.tool_save(input, approved),
            other => ToolExec::Done(Err(format!("herramienta desconocida «{other}»"))),
        }
    }

    fn agent_catalog(&self) -> &[CommandInfo] {
        &self.side.agent_cat
    }

    /// Tab index from `input["tab"]` (default: the active one).
    fn tool_tab(&self, input: &Value) -> Result<usize, String> {
        match opt_u64(input, "tab") {
            None => Ok(self.active),
            Some(id) => self.tab_index(id).ok_or_else(|| {
                format!("no hay ninguna pestaña con id {id} (usa get_editor_state)")
            }),
        }
    }

    fn tool_editable(&self, idx: usize) -> Result<(), String> {
        let t = &self.tabs[idx];
        let replacing = self.replace_job.as_ref().is_some_and(|j| j.tab == t.id);
        if let Some(r) = t.lock_reason(replacing) {
            return Err(format!("«{}» no se puede editar ahora: {r}", t.title()));
        }
        if self.transform_job.as_ref().is_some_and(|j| j.tab == t.id) {
            return Err("hay una transformación en curso en esta pestaña".into());
        }
        if !matches!(t.doc.load_state(), LoadState::Ready) {
            return Err(format!("«{}» aún se está cargando", t.title()));
        }
        Ok(())
    }

    /// The narrowed (editable) lines of tab `idx`, 1-based and inclusive,
    /// for messages to the model (0.5.0 core narrowing).
    fn narrowed_span(&self, idx: usize) -> Option<(u64, u64)> {
        let l = crate::lineview::narrowed_lines(&self.tabs[idx].doc)?;
        Some((l.start + 1, l.end.max(l.start + 1)))
    }

    /// `Err` with a message for the model when changing `r` would touch text
    /// outside the narrowed region of tab `idx` (the document refuses such
    /// edits anyway; this explains why and what to do).
    fn check_narrowed_edit(&self, idx: usize, r: &std::ops::Range<u64>) -> Result<(), String> {
        if self.tabs[idx].doc.check_editable_range(r).is_ok() {
            return Ok(());
        }
        let span = match self.narrowed_span(idx) {
            Some((a, b)) => format!("las líneas {a}–{b}"),
            None => "una parte del documento".to_string(),
        };
        Err(format!(
            "fuera de la zona editable: la pestaña está estrechada a {span} (Ver › Estrechar); edita solo dentro de esas líneas o pide al usuario que amplíe la vista (view.widen)"
        ))
    }

    fn tab_state(&self, i: usize) -> Value {
        let t = &self.tabs[i];
        let lc = t.doc.line_count();
        let replacing = self.replace_job.as_ref().is_some_and(|j| j.tab == t.id);
        let load = match t.doc.load_state() {
            LoadState::Ready => "listo".to_string(),
            LoadState::Indexing { progress } => {
                format!("indexando líneas ({:.0} %)", progress * 100.0)
            }
            LoadState::Copying { progress } => format!("copiando ({:.0} %)", progress * 100.0),
            LoadState::Transcoding { progress } => {
                format!("convirtiendo a UTF-8 ({:.0} %)", progress * 100.0)
            }
            LoadState::Failed(e) => format!("error: {e}"),
        };
        let title = t.title();
        json!({
            "tab": t.id,
            "title": title,
            "path": t.doc.path().map(|p| p.display().to_string()),
            "active": i == self.active,
            "size_bytes": t.doc.byte_len(),
            "lines": if lc.complete { json!(lc.known) } else { json!({"known": lc.known, "estimated": lc.estimated, "indexing": true}) },
            "encoding": t.doc.encoding().name(),
            "bom": t.doc.has_bom(),
            "eol": eol_label(t.doc.newline()),
            "language": language_of(&title),
            "unsaved_changes": t.doc.is_dirty(),
            "read_only": t.lock_reason(replacing),
            "narrowed_lines": self.narrowed_span(i).map(|(a, b)| json!({"first": a, "last": b})),
            "load_state": load,
        })
    }

    /// Line (1-based) and char column (1-based) of `off`, if indexed.
    fn line_col_of(&self, idx: usize, off: u64) -> Option<(u64, u64)> {
        let doc = &self.tabs[idx].doc;
        let line = doc.line_of_offset(off)?;
        let start = doc.offset_of_line(line)?;
        let col = if off - start <= 1 << 20 {
            doc.text(start..off).chars().count() as u64
        } else {
            off - start
        };
        Some((line + 1, col + 1))
    }

    fn tool_state(&self) -> ToolOutput {
        let tabs: Vec<Value> = (0..self.tabs.len()).map(|i| self.tab_state(i)).collect();
        let t = &self.tabs[self.active];
        let (ranges, primary) = t.ed.selection_ranges();
        let sels: Vec<Value> = ranges
            .iter()
            .take(20)
            .map(|r| {
                let a = self.line_col_of(self.active, r.start);
                let b = self.line_col_of(self.active, r.end);
                json!({
                    "start": a.map(|(l, c)| json!({"line": l, "column": c})),
                    "end": b.map(|(l, c)| json!({"line": l, "column": c})),
                    "bytes": r.end - r.start,
                })
            })
            .collect();
        let state = json!({
            "app": format!("My Edit {}", super::VERSION),
            "tabs": tabs,
            "active_tab": t.id,
            "selections": sels,
            "selection_count": ranges.len(),
            "primary_selection": primary,
            "panels": {
                "ia": self.side.agent.open,
                "datos": self.json.open,
                "git": self.side.git.panel_open,
                "explorador": self.side.explorer.open,
                "barra_de_busqueda": self.find_open,
                "resultados_de_busqueda": self.results_open && t.results.is_some(),
            },
            "explorer_root": self.side.explorer.root.as_ref().map(|p| p.display().to_string()),
            "limits": {"read_lines": MAX_READ_LINES, "read_bytes": MAX_READ_BYTES, "search_results": MAX_SEARCH_RESULTS},
        });
        Ok(serde_json::to_string_pretty(&state).unwrap_or_default())
    }

    fn tool_read(&self, input: &Value) -> ToolOutput {
        let idx = self.tool_tab(input)?;
        let t = &self.tabs[idx];
        let doc = &t.doc;
        let len = doc.byte_len();
        if let Some(off) = opt_u64(input, "byte_offset") {
            if off > len {
                return Err(format!(
                    "byte_offset {off} está fuera del documento ({len} bytes)"
                ));
            }
            let count = opt_u64(input, "byte_count")
                .unwrap_or(4096)
                .min(MAX_READ_BYTES);
            let mut a = off;
            while a > 0 && !doc.is_char_boundary(a) {
                a -= 1;
            }
            let mut b = (a + count).min(len);
            while b < len && !doc.is_char_boundary(b) {
                b += 1;
            }
            let line = doc.line_of_offset(a).map_or(String::new(), |l| {
                format!(", empieza en la línea {}", l + 1)
            });
            return Ok(format!(
                "«{}»: bytes {a}–{b} de {len}{line}\n{}",
                t.title(),
                doc.text(a..b)
            ));
        }
        let lc = doc.line_count();
        let start = opt_u64(input, "start_line").unwrap_or(1).max(1);
        let count = opt_u64(input, "line_count")
            .unwrap_or(200)
            .clamp(1, MAX_READ_LINES);
        if start > lc.known {
            return Err(if lc.complete {
                format!(
                    "la línea {start} no existe: el documento tiene {} líneas",
                    lc.known
                )
            } else {
                format!(
                    "el índice de líneas aún se está construyendo ({} de unas {} líneas); lee por bytes con byte_offset o espera",
                    lc.known, lc.estimated
                )
            });
        }
        let end = (start - 1 + count).min(lc.known);
        let width = end.to_string().len();
        let mut out = String::new();
        let mut last = start - 1;
        for n in (start - 1)..end {
            let Some(text) = doc.line_slice(n, 0, MAX_LINE_CHARS * 4) else {
                break;
            };
            let full = doc.line_len(n).unwrap_or(0);
            let shown: String = text.chars().take(MAX_LINE_CHARS as usize).collect();
            let mut line = format!("{:>width$}│{shown}", n + 1);
            if full > shown.len() as u64 {
                line += &format!(" …[línea recortada: {full} bytes]");
            }
            line.push('\n');
            if out.len() + line.len() > MAX_READ_BYTES as usize {
                break;
            }
            out += &line;
            last = n + 1;
        }
        let total = if lc.complete {
            format!("{}", lc.known)
        } else {
            format!("~{} (índice en curso)", lc.estimated)
        };
        let mut head = format!("«{}»: líneas {start}–{last} de {total}\n", t.title());
        if last < end {
            head += &format!(
                "(recortado por tamaño; continúa en la línea {})\n",
                last + 1
            );
        }
        Ok(head + &out)
    }

    fn tool_search(&mut self, input: &Value) -> ToolExec {
        let idx = match self.tool_tab(input) {
            Ok(i) => i,
            Err(e) => return ToolExec::Done(Err(e)),
        };
        let q = SearchQuery {
            pattern: input["pattern"].as_str().unwrap_or("").to_string(),
            mode: if input["regex"].as_bool() == Some(true) {
                SearchMode::Regex
            } else {
                SearchMode::Plain
            },
            case_sensitive: input["case_sensitive"].as_bool() == Some(true),
            whole_word: input["whole_word"].as_bool() == Some(true),
            ..SearchQuery::plain("")
        };
        let m = match Matcher::new(&q) {
            Ok(m) => m,
            Err(e) => return ToolExec::Done(Err(format!("búsqueda no válida: {e}"))),
        };
        let max = opt_u64(input, "max_results")
            .unwrap_or(50)
            .clamp(1, MAX_SEARCH_RESULTS) as usize;
        let t = &mut self.tabs[idx];
        let from = match opt_u64(input, "from_line") {
            Some(l) if l > 1 => match t.doc.offset_of_line(l - 1) {
                Some(o) => o,
                None => return ToolExec::Done(Err(format!("la línea {l} aún no está indexada"))),
            },
            _ => 0,
        };
        let tab_id = t.id;
        let title = t.title();
        let snap = t.doc.snapshot();
        let version = t.doc.version();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let len = snap.len();
            let mut pos = from;
            let mut hits: Vec<(Range<u64>, String)> = Vec::new();
            while hits.len() <= max && pos <= len {
                let Some(r) = snap.find_next(&m, pos) else {
                    break;
                };
                if r.start < pos {
                    break;
                }
                let a = r.start.saturating_sub(160);
                let b = (r.end + 160).min(len);
                let ctx_text = snap.text(a..b).into_owned();
                let rs = (r.start - a) as usize;
                let re = ((r.end - a) as usize).min(ctx_text.len());
                let ls = ctx_text[..rs.min(ctx_text.len())]
                    .rfind('\n')
                    .map_or(0, |i| i + 1);
                let le = ctx_text[re..].find('\n').map_or(ctx_text.len(), |i| re + i);
                let line: String = ctx_text
                    .get(ls..le)
                    .unwrap_or("")
                    .trim_end_matches('\r')
                    .chars()
                    .take(300)
                    .collect();
                pos = if r.is_empty() { r.end + 1 } else { r.end };
                hits.push((r, line));
            }
            let _ = tx.send(hits);
        });
        ToolExec::Pending(Box::new(move |app: &mut MyEditApp| {
            let hits = match rx.try_recv() {
                Ok(h) => h,
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => return Some(Err("la búsqueda falló".into())),
            };
            let doc = app.tabs.iter().find(|t| t.id == tab_id).map(|t| &t.doc);
            let more = hits.len() > max;
            let mut out = if hits.is_empty() {
                format!("Sin coincidencias en «{title}».")
            } else {
                format!(
                    "{}{} coincidencias en «{title}»:\n",
                    if more { "Más de " } else { "" },
                    hits.len().min(max)
                )
            };
            for (r, line) in hits.iter().take(max) {
                let ln = doc
                    .filter(|d| d.version() == version)
                    .and_then(|d| d.line_of_offset(r.start))
                    .map_or("?".to_string(), |l| (l + 1).to_string());
                out += &format!("línea {ln} (byte {}): {line}\n", r.start);
            }
            if more {
                out += "Hay más resultados: repite con from_line o afina el patrón.\n";
            }
            Some(Ok(out))
        }))
    }

    /// Byte range and text of one `edit_document` change.
    fn edit_range(&self, idx: usize, e: &Value) -> Result<(Range<u64>, String), String> {
        let t = &self.tabs[idx];
        let doc = &t.doc;
        let nl = doc.newline();
        let raw = e["new_text"].as_str().unwrap_or("");
        if raw.len() > MAX_EDIT_BYTES {
            return Err("new_text es demasiado grande (máximo 4 MB por cambio)".into());
        }
        let expected = e["expected"].as_str();
        let check = |cur: &str| -> Result<(), String> {
            match expected {
                Some(x)
                    if x.replace("\r\n", "\n").trim_end_matches('\n')
                        != cur.replace("\r\n", "\n").trim_end_matches('\n') =>
                {
                    let cur: String = cur.chars().take(2000).collect();
                    Err(format!(
                        "el texto actual no coincide con expected; ahora es:\n{cur}"
                    ))
                }
                _ => Ok(()),
            }
        };
        if e["at_selection"].as_bool() == Some(true) {
            let r = t.ed.selection();
            check(&doc.text(r.clone()))?;
            return Ok((r, crate::text::normalize_newlines(raw, nl)));
        }
        let s = e["start_line"]
            .as_u64()
            .ok_or("cada cambio necesita start_line (o at_selection: true)")?;
        let end_line = e["end_line"].as_u64().unwrap_or(s);
        let lc = doc.line_count();
        let n = lc.known;
        let need = end_line.max(s.saturating_sub(1));
        if !lc.complete && need + 1 >= n {
            return Err(
                "el índice de líneas aún se está construyendo; espera o edita más arriba".into(),
            );
        }
        let len = doc.byte_len();
        if end_line + 1 == s {
            // Insertion before line s.
            if s <= n {
                let off = doc.offset_of_line(s - 1).ok_or("línea no indexada")?;
                let text = crate::text::normalize_newlines(raw, nl);
                let text = if text.ends_with(nl) { text } else { text + nl };
                return Ok((off..off, text));
            }
            if s == n + 1 {
                let text = crate::text::normalize_newlines(raw, nl);
                let text = if len > 0 { format!("{nl}{text}") } else { text };
                return Ok((len..len, text));
            }
            return Err(format!(
                "start_line {s} está fuera del documento ({n} líneas)"
            ));
        }
        if end_line < s || end_line > n {
            return Err(format!(
                "rango de líneas {s}–{end_line} no válido (el documento tiene {n} líneas)"
            ));
        }
        let start = doc.offset_of_line(s - 1).ok_or("línea no indexada")?;
        let content_end = doc.line_range(end_line - 1).ok_or("línea no indexada")?.end;
        if content_end - start <= 4 << 20 {
            check(&doc.text(start..content_end))?;
        }
        if raw.is_empty() {
            // Delete the lines with their line break.
            return Ok(if end_line < n {
                (
                    start..doc.offset_of_line(end_line).ok_or("línea no indexada")?,
                    String::new(),
                )
            } else if s > 1 {
                let prev_end = doc.line_range(s - 2).ok_or("línea no indexada")?.end;
                (prev_end..content_end, String::new())
            } else {
                (start..content_end, String::new())
            });
        }
        let raw = raw
            .strip_suffix("\r\n")
            .or_else(|| raw.strip_suffix('\n'))
            .unwrap_or(raw);
        Ok((start..content_end, crate::text::normalize_newlines(raw, nl)))
    }

    fn tool_edit(&mut self, input: &Value) -> ToolOutput {
        let idx = self.tool_tab(input)?;
        self.tool_editable(idx)?;
        let list = input["edits"].as_array().ok_or("falta edits")?;
        if list.is_empty() {
            return Err("edits está vacío".into());
        }
        let mut edits = Vec::new();
        for (i, e) in list.iter().enumerate() {
            let r = self
                .edit_range(idx, e)
                .map_err(|m| format!("cambio {}: {m}", i + 1))?;
            self.check_narrowed_edit(idx, &r.0)
                .map_err(|m| format!("cambio {}: {m}", i + 1))?;
            edits.push(r);
        }
        edits.sort_by_key(|(r, _)| (r.start, r.end));
        for w in edits.windows(2) {
            if w[1].0.start < w[0].0.end {
                return Err("dos cambios se solapan; combínalos en uno".into());
            }
        }
        let first = edits[0].0.start;
        let t = &mut self.tabs[idx];
        t.doc
            .apply_edits(&edits)
            .map_err(crate::editor::edit_error_text)?;
        t.ed.set_caret(&mut t.doc, first, false);
        t.mark_results_stale();
        let lc = t.doc.line_count();
        let title = t.title();
        Ok(format!(
            "Aplicado{} en «{title}» como un solo paso de deshacer. El documento tiene ahora {} líneas{}.",
            if edits.len() == 1 {
                " 1 cambio".to_string()
            } else {
                format!("s {} cambios", edits.len())
            },
            lc.known,
            if lc.complete { "" } else { " (índice en curso)" }
        ))
    }

    /// Byte offset of 1-based `line` / char `col` (clamped to the line).
    fn offset_at(&self, idx: usize, line: u64, col: Option<u64>) -> Result<u64, String> {
        let doc = &self.tabs[idx].doc;
        let r = doc
            .line_range(line - 1)
            .ok_or_else(|| format!("la línea {line} no existe o no está indexada"))?;
        let Some(c) = col.filter(|c| *c > 1) else {
            return Ok(r.start);
        };
        let take = (r.end - r.start).min(4 << 20);
        let text = doc.text(r.start..r.start + take);
        let off = text
            .char_indices()
            .nth((c - 1) as usize)
            .map_or(text.len(), |(i, _)| i);
        Ok(r.start + off as u64)
    }

    fn tool_select(&mut self, input: &Value) -> ToolOutput {
        let idx = self.tool_tab(input)?;
        let sl = opt_u64(input, "start_line").ok_or("falta start_line")?;
        let a = self.offset_at(idx, sl, opt_u64(input, "start_column"))?;
        let b = match opt_u64(input, "end_line") {
            Some(el) => self.offset_at(idx, el, opt_u64(input, "end_column"))?,
            None => match opt_u64(input, "end_column") {
                Some(c) => self.offset_at(idx, sl, Some(c))?,
                None => a,
            },
        };
        let (mut a, mut b) = (a.min(b), a.max(b));
        // A narrowed tab only shows (and edits) its editable lines: the
        // selection is clipped to them.
        let mut clipped = String::new();
        if let Some(g) = self.tabs[idx].doc.editable_range() {
            let (ca, cb) = (a.clamp(g.start, g.end), b.clamp(g.start, g.end));
            if (ca, cb) != (a, b) {
                let span = self
                    .narrowed_span(idx)
                    .map_or(String::new(), |(x, y)| format!(" (líneas {x}–{y})"));
                clipped = format!(
                    " Recortada a la zona estrechada{span}: el resto del documento no está visible ni es editable."
                );
                (a, b) = (ca, cb);
            }
        }
        self.active = idx;
        let t = &mut self.tabs[idx];
        t.ed.select(&mut t.doc, a..b);
        self.focus_editor = true;
        Ok(if a == b {
            format!("Cursor en la línea {sl}.{clipped}")
        } else {
            format!("Seleccionados {} bytes.{clipped}", b - a)
        })
    }

    /// Diff of the unsaved changes of tab `idx` against its file.
    fn save_preview(&self, idx: usize, target: Option<&Path>) -> String {
        let t = &self.tabs[idx];
        let doc = &t.doc;
        let len = doc.byte_len();
        let mut s = String::new();
        let target_path = target.or(doc.path());
        // Asking about a file on another computer already contacts it.
        let unseen = target.is_some_and(|p| self.is_foreign(p));
        match target_path {
            Some(p) => {
                s += &format!("Archivo: {}\n", p.display());
                if unseen {
                    s += "¡Atención: está en otro equipo de la red! Si ya existe, se sobrescribirá.\n";
                } else if target.is_some() && p.exists() && Some(p) != doc.path() {
                    s += "¡Atención: ya existe y se sobrescribirá!\n";
                }
            }
            None => s += "Sin ruta: se abrirá «Guardar como».\n",
        }
        s += &format!(
            "Tamaño: {len} bytes · {} · {}\n",
            doc.encoding().name(),
            eol_label(doc.newline())
        );
        if !doc.is_dirty() && target.is_none() {
            s += "No hay cambios sin guardar.\n";
            return s;
        }
        let Some(p) = target_path.filter(|p| !unseen && p.is_file()) else {
            return s;
        };
        let disk_len = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        if len > MAX_DIFF_BYTES || disk_len > MAX_DIFF_BYTES {
            s += "\n(Archivo demasiado grande para mostrar las diferencias.)\n";
            return s;
        }
        let Ok(old) = std::fs::read(p) else {
            return s;
        };
        let Ok(old) = String::from_utf8(old) else {
            s += "\n(El archivo en disco no es UTF-8: no se muestran las diferencias.)\n";
            return s;
        };
        let new = doc.text(0..len);
        let name = p
            .file_name()
            .map_or("archivo".into(), |n| n.to_string_lossy().into_owned());
        let diff = myedit_git::diff::unified(&name, &name, &old, &new, 2);
        if diff.trim().is_empty() {
            s += "\nEl contenido es igual al del disco.\n";
        } else {
            let d: String = diff.chars().take(20_000).collect();
            s += "\n";
            s += &d;
            if d.len() < diff.len() {
                s += "\n\n¡Atención: hay más cambios que no se muestran aquí!\n";
            }
        }
        s
    }

    pub(super) fn tool_command(
        &mut self,
        ctx: &Context,
        input: &Value,
        approved: bool,
    ) -> ToolExec {
        let id = input["id"].as_str().unwrap_or("").to_string();
        let Some(info) = self.agent_catalog().iter().find(|c| c.id == id).cloned() else {
            return ToolExec::Done(Err(format!("comando desconocido o no permitido «{id}»")));
        };
        let idx = match self.tool_tab(input) {
            Ok(i) => i,
            Err(e) => return ToolExec::Done(Err(e)),
        };
        if needs_approval(&id) && !approved {
            let mut preview = format!("La IA quiere ejecutar «{}» ({}).", info.name, info.place);
            if id == "file.save" || id == "file.close_tab" {
                preview += "\n\n";
                preview += &self.save_preview(idx, None);
            }
            if id == "web.open_selection" {
                // The address is read from the active tab, also when it runs.
                if self.active != idx {
                    self.active = idx;
                    self.on_tab_switch();
                }
                match self.url_at_caret() {
                    Some(u) => preview += &format!("\n\nDirección: {u}"),
                    None => preview += "\n\nNo hay ninguna dirección en la selección.",
                }
            }
            return ToolExec::Approval(Approval {
                title: format!("¿Ejecutar «{}»?", info.name.trim_end_matches('…')),
                preview,
            });
        }
        if self.active != idx {
            self.active = idx;
            self.on_tab_switch();
        }
        let before = self.message.as_ref().map(|m| m.0.clone());
        let errors = self.errors.len();
        let had_dialog = self.dialog.is_some();
        let had_job = self.transform_job.is_some();
        let version = self.tabs[idx].doc.version();
        // Without approval the settings are frozen while the command runs
        // and for a few frames after it (its effects settle), and any
        // change is undone then: an allowed command can never persist a
        // setting, whatever its code does (see `agent_guard_tick`).
        let guarded = !approved && !needs_approval(&id);
        if guarded {
            let user_input = super::frame_has_user_input(ctx);
            self.agent_guard_start(user_input);
        }
        let r = self.run_command(ctx, &id);
        if let Err(e) = r {
            return ToolExec::Done(Err(e));
        }
        // Refused by the 0.5.0 narrowing (core editable-range guard): an
        // error for the model, not a success with a status message.
        if let Some((m, _)) = &self.message {
            use crate::editor::{NARROW_LOCKED, REDO_OUTSIDE, UNDO_OUTSIDE};
            let refused = [NARROW_LOCKED, UNDO_OUTSIDE, REDO_OUTSIDE].contains(&m.as_str());
            let unchanged = self
                .tabs
                .get(idx)
                .is_some_and(|t| t.doc.version() == version);
            if refused && unchanged && (Some(m) != before.as_ref() || id.starts_with("edit.")) {
                let span = self
                    .narrowed_span(idx)
                    .map_or(String::new(), |(a, b)| format!(" (líneas {a}–{b})"));
                return ToolExec::Done(Err(format!(
                    "{m}. La pestaña está estrechada{span}: solo se puede cambiar el texto de esa zona; pide al usuario que amplíe la vista (view.widen) si hace falta"
                )));
            }
        }
        if !had_job && self.transform_job.is_some() {
            return self.wait_transform();
        }
        let mut out = format!("Ejecutado «{}».", info.name.trim_end_matches('…'));
        if let Some((m, _)) = &self.message {
            if Some(m) != before.as_ref() {
                out += &format!(" Mensaje: {m}");
            }
        }
        for e in self.errors.iter().skip(errors) {
            out += &format!(" Error mostrado al usuario: {e}");
        }
        if !had_dialog && self.dialog.is_some() || self.side.modal_open() {
            out += " Se ha abierto un diálogo: lo completa el usuario.";
        }
        ToolExec::Done(Ok(out))
    }

    /// Waits for the running transformation job.
    fn wait_transform(&mut self) -> ToolExec {
        ToolExec::Pending(Box::new(|app: &mut MyEditApp| {
            if app.transform_job.is_some() {
                return None;
            }
            let msg = app
                .message
                .as_ref()
                .map_or("Transformación terminada.".to_string(), |m| m.0.clone());
            Some(Ok(msg))
        }))
    }

    pub(super) fn tool_transform(
        &mut self,
        ctx: &Context,
        input: &Value,
        approved: bool,
    ) -> ToolExec {
        let id = input["id"].as_str().unwrap_or("");
        if !self
            .agent_catalog()
            .iter()
            .any(|c| c.id == id && c.transform)
        {
            return ToolExec::Done(Err(format!("«{id}» no es una transformación")));
        }
        let idx = match self.tool_tab(input) {
            Ok(i) => i,
            Err(e) => return ToolExec::Done(Err(e)),
        };
        if let Err(e) = self.tool_editable(idx) {
            return ToolExec::Done(Err(e));
        }
        if self.active != idx {
            self.active = idx;
            self.on_tab_switch();
        }
        if input["scope"] == "document" {
            // Narrowed: "the document" is the editable region.
            let t = &mut self.tabs[idx];
            let all = t.doc.editable_range().unwrap_or(0..t.doc.byte_len());
            t.ed.select(&mut t.doc, all);
        } else if self.tabs[idx].ed.selection().is_empty()
            && self.tabs[idx].ed.selection_count() == 1
        {
            return ToolExec::Done(Err(
                "no hay nada seleccionado: usa set_selection o scope \"document\"".into(),
            ));
        }
        let version = self.tabs[idx].doc.version();
        let input = json!({"id": id});
        // Through the same gate as run_command: without the user's
        // approval the settings guard runs (a transformation must never
        // persist a setting either), and one that needs approval asks.
        match self.tool_command(ctx, &input, approved) {
            ToolExec::Done(Ok(msg)) => {
                let changed = self.tabs[idx].doc.version() != version;
                ToolExec::Done(Ok(if changed {
                    format!("{msg} (un paso de deshacer)")
                } else {
                    format!("{msg} El texto no cambió.")
                }))
            }
            other => other,
        }
    }

    fn tool_query(&mut self, input: &Value) -> ToolExec {
        use myedit_json::{
            detect_format, looks_like_sql, parse_sql, run_plan, AnalysisJob, Control, Filter,
            Format, Layout, Plan, SNIFF_BYTES,
        };
        let idx = match self.tool_tab(input) {
            Ok(i) => i,
            Err(e) => return ToolExec::Done(Err(e)),
        };
        let q = input["query"].as_str().unwrap_or("").trim().to_string();
        let limit = opt_u64(input, "limit")
            .unwrap_or(50)
            .clamp(1, MAX_QUERY_ROWS) as usize;
        let t = &mut self.tabs[idx];
        if !matches!(
            t.doc.load_state(),
            LoadState::Ready | LoadState::Indexing { .. }
        ) {
            return ToolExec::Done(Err("el documento aún se está cargando".into()));
        }
        let path = t.doc.path().map(Path::to_path_buf);
        let title = t.title();
        let snap = Arc::new(t.doc.snapshot());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let run = || -> Result<String, String> {
                let len = snap.len();
                let head = snap.bytes(0..len.min(SNIFF_BYTES)).into_owned();
                let format = detect_format(path.as_deref(), &head, len)
                    .ok_or("el documento no parece JSON, JSON Lines, CSV/TSV ni un volcado SQL")?;
                let plan = if looks_like_sql(&q) {
                    parse_sql(&q)
                        .and_then(|s| s.plan())
                        .map_err(|e| e.to_string())?
                } else {
                    Plan::filter(Arc::new(Filter::parse(&q).map_err(|e| e.to_string())?))
                };
                let layout = match format {
                    Format::Csv(_) => AnalysisJob::run_blocking(&*snap, format).map(|(l, _)| l),
                    f => Layout::build_format(&*snap, f, &Control::default()),
                }
                .ok_or("no se pudo analizar la estructura del documento")?;
                let layout = match (&plan.table, layout.sql()) {
                    (Some(name), Some((sql, sel))) => match sql.table(name) {
                        Some(i) if i != sel => layout.with_table(i).ok_or("tabla no disponible")?,
                        Some(_) => layout,
                        None => {
                            return Err(format!(
                                "la tabla «{name}» no está en el volcado (tablas: {})",
                                sql.tables
                                    .iter()
                                    .map(|t| t.name.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ))
                        }
                    },
                    _ => layout,
                };
                let res = run_plan(&*snap, &layout, &plan);
                if let Some(e) = res.error {
                    return Err(e);
                }
                let mut out = format!("«{title}» ({}): ", format.label());
                if let Some(tb) = res.table {
                    out += &format!(
                        "{} filas agrupadas\n{}\n",
                        tb.rows.len(),
                        tb.headers.join("\t")
                    );
                    for r in tb.rows.iter().take(limit) {
                        out += &r.join("\t");
                        out.push('\n');
                    }
                    if tb.rows.len() > limit || tb.truncated {
                        out += "(hay más filas)\n";
                    }
                    return Ok(out);
                }
                out += &format!("{} registros coinciden", res.matched);
                if let Some(n) = res.records {
                    out += &format!(" de {n}");
                }
                out += ".\n";
                for m in res.matches.iter().take(limit) {
                    let end = m.range.end.min(m.range.start + 1500);
                    let text = snap.text(m.range.start..end);
                    out += &format!("línea {}: {}", m.line + 1, text.trim_end());
                    if end < m.range.end {
                        out += " …";
                    }
                    out.push('\n');
                }
                if res.matches.len() > limit || res.limit_reached {
                    out += "(hay más registros: usa LIMIT o un filtro más preciso)\n";
                }
                Ok(out)
            };
            let _ = tx.send(run());
        });
        ToolExec::Pending(Box::new(move |_app: &mut MyEditApp| match rx.try_recv() {
            Ok(r) => Some(r),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err("la consulta falló".into())),
        }))
    }

    fn tool_list_commands(&self, input: &Value) -> ToolOutput {
        let q = input["query"].as_str().unwrap_or("").to_lowercase();
        let reg = self.cmds.reg.clone();
        let mut out = String::new();
        let mut n = 0;
        for c in self.agent_catalog() {
            let hay = format!("{} {} {}", c.id, c.name, c.place).to_lowercase();
            if !q.is_empty() && !q.split_whitespace().all(|w| hay.contains(w)) {
                continue;
            }
            n += 1;
            if n > 60 {
                out += "(hay más; afina la búsqueda)\n";
                break;
            }
            let cmd = reg.get(c.id);
            let state = match cmd.map(|x| x.is_enabled(self)) {
                Some(Err(r)) if !r.is_empty() => format!("no disponible: {r}"),
                Some(Err(_)) => "no disponible ahora".into(),
                _ => "disponible".into(),
            };
            let checked = cmd.and_then(|x| x.checked).map_or(String::new(), |f| {
                if f(self) {
                    " [activado]".into()
                } else {
                    " [desactivado]".into()
                }
            });
            out += &format!(
                "{} — {} ({}){}{}{} — {state}\n",
                c.id,
                c.name,
                c.place,
                if c.keys.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", c.keys)
                },
                checked,
                if c.approval { " (confirmación)" } else { "" },
            );
        }
        Ok(if out.is_empty() {
            "Ningún comando coincide.".into()
        } else {
            out
        })
    }

    fn tool_activate(&mut self, input: &Value) -> ToolOutput {
        let idx = self.tool_tab(input)?;
        if self.active != idx {
            self.active = idx;
            self.on_tab_switch();
        }
        Ok(format!("Pestaña activa: «{}».", self.tabs[idx].title()))
    }

    /// Folders of the open files.
    fn open_dirs(&self) -> impl Iterator<Item = &Path> {
        self.tabs
            .iter()
            .filter_map(|t| t.doc.path().and_then(Path::parent))
    }

    /// Whether `p` is on another computer (or a device) that the user has
    /// not opened anything from. Never touches the disk or the network.
    pub(super) fn is_foreign(&self, p: &Path) -> bool {
        self.open_dirs()
            .chain(self.side.explorer.root.as_deref())
            .all(|d| myedit_lsp::remote::leaves_share(p, d))
            && myedit_lsp::remote::is_remote(p)
    }

    /// Before opening a path that came from the text of a document: asks
    /// when it is on a computer the user has not opened anything from
    /// (Windows would identify the user to it).
    pub(super) fn confirm_foreign(&self, p: &Path) -> bool {
        !self.is_foreign(p)
            || rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Warning)
                .set_title("Archivo de otro equipo")
                .set_description(format!(
                    "{}\n\nEstá en otro equipo de la red. Al abrirlo, Windows se identifica ante ese equipo con tu usuario.\n\n¿Abrirlo?",
                    p.display()
                ))
                .set_buttons(rfd::MessageButtons::YesNo)
                .show()
                == rfd::MessageDialogResult::Yes
    }

    /// Whether the user is already working where `canon` is: the folder of
    /// an open file (not its subfolders: one file open in the home folder
    /// does not offer everything in it) or the explorer's tree.
    fn in_working_dirs(&self, canon: &Path) -> bool {
        self.open_dirs()
            .any(|d| std::fs::canonicalize(d).is_ok_and(|d| canon.parent() == Some(d.as_path())))
            || self
                .side
                .explorer
                .root
                .as_ref()
                .and_then(|d| std::fs::canonicalize(d).ok())
                .is_some_and(|d| canon.starts_with(d))
    }

    fn tool_open(&mut self, input: &Value, approved: bool) -> ToolExec {
        let raw = input["path"].as_str().unwrap_or("");
        let path = PathBuf::from(raw);
        if !path.is_absolute() {
            return ToolExec::Done(Err("path debe ser una ruta absoluta".into()));
        }
        if !approved && self.is_foreign(&path) {
            return ToolExec::Approval(Approval {
                title: "¿Abrir un archivo de otro equipo para la IA?".into(),
                preview: format!(
                    "La IA quiere abrir {raw}, que está en otro equipo de la red. Al abrirlo, Windows se identifica ante ese equipo con tu usuario. Recházalo si no lo reconoces."
                ),
            });
        }
        if !path.is_file() {
            return ToolExec::Done(Err(format!("no existe el archivo {raw}")));
        }
        let canon = std::fs::canonicalize(&path).unwrap_or(path.clone());
        let inside = self.in_working_dirs(&canon);
        if !inside && !approved {
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            return ToolExec::Approval(Approval {
                title: "¿Abrir un archivo para la IA?".into(),
                preview: format!(
                    "La IA quiere abrir {raw} ({size} bytes), fuera de las carpetas en las que estás trabajando. Podrá leer su contenido."
                ),
            });
        }
        let before = self.tabs.len();
        self.open_path(path);
        let t = &self.tabs[self.active];
        if t.doc.path().is_none() && self.tabs.len() == before {
            return ToolExec::Done(Err("no se pudo abrir el archivo".into()));
        }
        ToolExec::Done(Ok(format!(
            "Abierto en la pestaña {} («{}», {} bytes).",
            t.id,
            t.title(),
            t.doc.byte_len()
        )))
    }

    fn tool_new(&mut self, input: &Value) -> ToolOutput {
        let text = input["text"].as_str().unwrap_or("");
        if text.len() > MAX_EDIT_BYTES {
            return Err("el texto es demasiado grande (máximo 4 MB)".into());
        }
        self.new_tab();
        let t = &mut self.tabs[self.active];
        if !text.is_empty() {
            let text = crate::text::normalize_newlines(text, t.doc.newline());
            t.doc
                .insert(0, &text)
                .map_err(crate::editor::edit_error_text)?;
            t.ed.set_caret(&mut t.doc, 0, false);
        }
        Ok(format!("Creada la pestaña {} («{}»).", t.id, t.title()))
    }

    fn tool_save(&mut self, input: &Value, approved: bool) -> ToolExec {
        let idx = match self.tool_tab(input) {
            Ok(i) => i,
            Err(e) => return ToolExec::Done(Err(e)),
        };
        let target = input["path"].as_str().map(PathBuf::from);
        if let Some(p) = &target {
            if !p.is_absolute() {
                return ToolExec::Done(Err("path debe ser una ruta absoluta".into()));
            }
            if (approved || !self.is_foreign(p)) && p.is_dir() {
                return ToolExec::Done(Err("path es una carpeta".into()));
            }
        }
        let Some(dest) = target
            .clone()
            .or(self.tabs[idx].doc.path().map(Path::to_path_buf))
        else {
            return ToolExec::Done(Err(
                "el documento no tiene archivo: indica path (ruta absoluta)".into(),
            ));
        };
        if !approved {
            let title = self.tabs[idx].title();
            return ToolExec::Approval(Approval {
                title: match &target {
                    Some(p) => format!("¿Guardar «{title}» como {}?", p.display()),
                    None => format!("¿Guardar los cambios de «{title}»?"),
                },
                preview: self.save_preview(idx, target.as_deref()),
            });
        }
        if self.tabs[idx].doc.is_saving() {
            return ToolExec::Done(Err("ya se está guardando este archivo".into()));
        }
        if let Err(e) = self.tool_editable(idx) {
            return ToolExec::Done(Err(e));
        }
        let errors = self.errors.len();
        let tab_id = self.tabs[idx].id;
        if !self.start_save(
            idx,
            dest.clone(),
            myedit_core::SaveOptions::default(),
            false,
        ) {
            let why = self.errors.get(errors).cloned().unwrap_or_else(|| {
                "el guardado necesita una decisión del usuario (diálogo abierto)".into()
            });
            return ToolExec::Done(Err(why));
        }
        if target.is_some() {
            self.settings.add_recent(&dest);
        }
        ToolExec::Pending(Box::new(move |app: &mut MyEditApp| {
            let Some(t) = app.tabs.iter().find(|t| t.id == tab_id) else {
                return Some(Err("la pestaña se cerró".into()));
            };
            if t.doc.is_saving() {
                return None;
            }
            Some(if t.doc.is_dirty() {
                Err("no se pudo guardar; My Edit muestra el motivo al usuario".into())
            } else {
                Ok(format!("Guardado en {}.", dest.display()))
            })
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::super::app_commands::build_registry;
    use crate::agent_tools::{catalog, system_prompt, tool_specs};

    /// Messages for the model never carry the indentation of a source
    /// line continuation (runs of spaces inside a string).
    #[test]
    fn messages_have_no_runs_of_spaces() {
        let src = include_str!("agent_exec.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        for (n, line) in code.lines().enumerate() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            let (Some(a), Some(b)) = (line.find('"'), line.rfind('"')) else {
                continue;
            };
            let lit = &line[a..=b];
            assert!(
                !lit.contains("   "),
                "agent_exec.rs:{}: {}",
                n + 1,
                line.trim()
            );
        }
    }

    #[test]
    fn real_registry_yields_valid_tools_and_prompt() {
        let r = build_registry();
        let transforms: Vec<&str> = crate::transforms_ui::commands()
            .iter()
            .map(|c| c.id)
            .collect();
        let cat = catalog(&r, |_| String::new(), &transforms);
        assert!(cat.len() > 100, "{}", cat.len());
        assert!(cat.iter().all(|c| !c.id.starts_with("ai.")));
        assert!(cat.iter().filter(|c| c.transform).count() > 30);
        let specs = tool_specs(&cat);
        let run = specs.iter().find(|s| s.name == "run_command").unwrap();
        let ids = run.schema["properties"]["id"]["enum"].as_array().unwrap();
        assert_eq!(ids.len(), cat.len());
        let p = system_prompt(&cat);
        for c in &cat {
            let listed = [",", "*", "\n"]
                .iter()
                .any(|end| p.contains(&format!(" {}{end}", c.id)));
            assert!(listed, "{}", c.id);
        }
        // Commands of every merged 0.6.0 feature reach the model without a
        // hand-written list (the catalog comes from the registry).
        for id in [
            "search.find_word_next",
            "view.preview",
            "macro.run",
            "tools.spell_toggle",
            "code.goto_definition",
            "git.panel",
            "explorer.toggle",
        ] {
            assert!(
                cat.iter().any(|c| c.id == id),
                "{id} missing from the agent catalog"
            );
        }
        assert!(p.len() < 24_000, "prompt too long: {}", p.len());
    }
}
