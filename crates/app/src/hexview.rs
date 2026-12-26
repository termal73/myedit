//! Hex / binary view of a document: `offset | 16 bytes | text`, virtualised
//! (only the visible rows are read, so a 16 GB file shows at once), with
//! byte-level editing (overwrite and insert) on the piece table and its
//! undo, selections copied as hex or text, go to offset and a background
//! search for byte patterns.
//!
//! The view works on the document bytes. A file opened as binary
//! ([`myedit_core::OpenOptions::binary`]) shows exactly the bytes on disk; a
//! text document converted from another encoding shows its UTF-8 content.

use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui::{
    self, pos2, vec2, Align2, CursorIcon, Event, EventFilter, FontId, Id, Key, Rect, Sense, Stroke,
    Ui,
};
use myedit_core::{Document, Snapshot};

use crate::editor::{edit_error_text, COPY_WARN_BYTES};
use crate::scroll;

/// Bytes per row.
pub const ROW: u64 = 16;

const SCROLLBAR: f32 = 14.0;
const PAD: f32 = 6.0;

/// Window read per step by the byte search.
const FIND_WINDOW: u64 = 4 << 20;

/// Longest byte pattern accepted by the search.
pub const MAX_PATTERN: usize = 4096;

/// Per-frame options of the hex view.
pub struct HexConfig<'a> {
    pub font_size: f32,
    pub request_focus: bool,
    pub interactive: bool,
    pub read_only: Option<&'a str>,
    /// On-screen pane (widget id).
    pub pane: u8,
    /// Shown but not active (the other tab group): no keyboard input, a
    /// click reports `activated`.
    pub passive: bool,
}

/// What the hex view asks the application to do.
#[derive(Default)]
pub struct HexOutput {
    pub message: Option<String>,
    pub edited: bool,
    pub activated: bool,
}

/// Which column the caret is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Column {
    #[default]
    Hex,
    Text,
}

/// A running byte search.
struct FindJob {
    cancel: Arc<AtomicBool>,
    scanned: Arc<AtomicU64>,
    result: Arc<Mutex<Option<Option<u64>>>>,
    len: u64,
    pattern_len: u64,
}

impl Drop for FindJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// State of the hex view of one tab.
#[derive(Default)]
pub struct HexView {
    caret: u64,
    anchor: u64,
    /// The next hex digit goes to the low nibble of the caret byte.
    low: bool,
    pub column: Column,
    /// Insert mode (typing inserts bytes); otherwise typing overwrites.
    pub insert: bool,
    /// First visible row.
    top: u64,
    page_rows: u64,
    vbar_grab: Option<f32>,
    /// Wheel scrolling not yet worth a whole row.
    wheel_px: f32,
    reveal: bool,
    /// Mouse drag: the byte it started on.
    press: Option<u64>,
    find: Option<FindJob>,
    /// Last pattern searched (for "Buscar siguiente"); `None` = any byte.
    pub last_pattern: Vec<Option<u8>>,
}

impl HexView {
    /// Widget id of the hex view in on-screen pane `pane`.
    pub fn id(pane: u8) -> Id {
        Id::unique("myedit-hexview").with(pane)
    }

    /// A view with the caret at `caret` (e.g. the text caret).
    pub fn at(caret: u64) -> HexView {
        HexView {
            caret,
            anchor: caret,
            reveal: true,
            page_rows: 30,
            ..HexView::default()
        }
    }

    pub fn caret(&self) -> u64 {
        self.caret
    }

    /// Selected bytes (`anchor..caret` ordered).
    pub fn selection(&self) -> Range<u64> {
        self.anchor.min(self.caret)..self.anchor.max(self.caret)
    }

    /// Selects `r` (caret at its end) and scrolls to it.
    pub fn select(&mut self, r: Range<u64>) {
        self.anchor = r.start;
        self.caret = r.end;
        self.low = false;
        self.reveal = true;
    }

    /// Moves the caret to `off` (clamped) and scrolls to it.
    pub fn goto(&mut self, doc: &Document, off: u64) {
        let off = off.min(doc.byte_len());
        self.select(off..off);
    }

    /// Search progress (0..=1) while searching.
    pub fn search_progress(&self) -> Option<f32> {
        self.find
            .as_ref()
            .map(|j| j.scanned.load(Ordering::Relaxed) as f32 / j.len.max(1) as f32)
    }

    fn clamp(&mut self, len: u64) {
        self.caret = self.caret.min(len);
        self.anchor = self.anchor.min(len);
    }

    fn move_to(&mut self, off: u64, extend: bool, len: u64) {
        self.caret = off.min(len);
        if !extend {
            self.anchor = self.caret;
        }
        self.low = false;
        self.reveal = true;
    }

    // ------------------------------------------------------------------
    // Editing (no UI; unit tested)
    // ------------------------------------------------------------------

    /// Types hex digit `d` (0..16) at the caret: the high nibble first, then
    /// the low one, which moves to the next byte. Overwrites the caret byte
    /// or, in insert mode or at the end, inserts a new byte.
    pub fn type_nibble(&mut self, doc: &mut Document, d: u8) -> Result<(), String> {
        check_byte_edits(doc)?;
        // Replacing a selection is one undo step (L6).
        doc.begin_undo_group();
        let r = self.type_nibble_in_group(doc, d);
        doc.end_undo_group();
        r
    }

    fn type_nibble_in_group(&mut self, doc: &mut Document, d: u8) -> Result<(), String> {
        let d = d & 0x0F;
        self.delete_selection_for_typing(doc)?;
        let len = doc.byte_len();
        let at = self.caret;
        if !self.low {
            if self.insert || at >= len {
                doc.replace_bytes(at..at, &[d << 4])
                    .map_err(edit_error_text)?;
            } else {
                let b = doc.bytes(at..at + 1)[0];
                doc.replace_bytes(at..at + 1, &[(d << 4) | (b & 0x0F)])
                    .map_err(edit_error_text)?;
            }
            self.low = true;
        } else {
            let b = doc
                .bytes(at..(at + 1).min(len))
                .first()
                .copied()
                .unwrap_or(0);
            doc.replace_bytes(at..(at + 1).min(len), &[(b & 0xF0) | d])
                .map_err(edit_error_text)?;
            self.low = false;
            self.caret = at + 1;
        }
        self.anchor = self.caret;
        self.reveal = true;
        Ok(())
    }

    /// Writes `bytes` at the caret (text column typing, paste): overwritten
    /// in place, or inserted in insert mode.
    pub fn write_bytes(&mut self, doc: &mut Document, bytes: &[u8]) -> Result<(), String> {
        if bytes.is_empty() {
            return Ok(());
        }
        check_byte_edits(doc)?;
        doc.begin_undo_group();
        let r = self.write_bytes_in_group(doc, bytes);
        doc.end_undo_group();
        r
    }

    fn write_bytes_in_group(&mut self, doc: &mut Document, bytes: &[u8]) -> Result<(), String> {
        self.delete_selection_for_typing(doc)?;
        let len = doc.byte_len();
        let at = self.caret;
        let end = if self.insert {
            at
        } else {
            (at + bytes.len() as u64).min(len)
        };
        doc.replace_bytes(at..end, bytes).map_err(edit_error_text)?;
        self.low = false;
        self.caret = at + bytes.len() as u64;
        self.anchor = self.caret;
        self.reveal = true;
        Ok(())
    }

    /// Typing over a selection: insert mode replaces it; overwrite mode
    /// starts at its first byte.
    fn delete_selection_for_typing(&mut self, doc: &mut Document) -> Result<(), String> {
        let s = self.selection();
        if s.is_empty() {
            return Ok(());
        }
        if self.insert {
            doc.replace_bytes(s.clone(), &[]).map_err(edit_error_text)?;
        }
        self.caret = s.start;
        self.anchor = s.start;
        self.low = false;
        Ok(())
    }

    /// Delete (`forward`) or Backspace: removes the selection, or one byte
    /// after / before the caret. Backspace in overwrite mode only moves back.
    pub fn delete(&mut self, doc: &mut Document, forward: bool) -> Result<(), String> {
        check_byte_edits(doc)?;
        let s = self.selection();
        let len = doc.byte_len();
        let r = if !s.is_empty() {
            s
        } else if forward {
            if self.caret >= len {
                return Ok(());
            }
            self.caret..self.caret + 1
        } else {
            if self.caret == 0 {
                return Ok(());
            }
            if !self.insert && !self.low {
                self.move_to(self.caret - 1, false, len);
                return Ok(());
            }
            self.caret - 1..self.caret
        };
        doc.replace_bytes(r.clone(), &[]).map_err(edit_error_text)?;
        self.move_to(r.start, false, len);
        Ok(())
    }

    /// Undo / redo, caret at the changed bytes.
    pub fn undo_redo(&mut self, doc: &mut Document, redo: bool) -> bool {
        let r = if redo { doc.redo() } else { doc.undo() };
        let len = doc.byte_len();
        match r {
            Some(r) => {
                self.move_to(r.start.min(len), false, len);
                true
            }
            None => false,
        }
    }

    // ------------------------------------------------------------------
    // Copy / paste
    // ------------------------------------------------------------------

    /// The selection as text for the clipboard: hex pairs separated by
    /// spaces, or the bytes as text (invalid UTF-8 shown as U+FFFD).
    pub fn selection_text(&self, doc: &Document, column: Column) -> Option<String> {
        let s = self.selection();
        if s.is_empty() {
            return None;
        }
        Some(match column {
            Column::Hex => hex_string(&doc.bytes(s)),
            Column::Text => String::from_utf8_lossy(&doc.bytes(s)).into_owned(),
        })
    }

    /// Copies the selection (as hex or text); `Err` explains why not.
    pub fn copy(&self, ctx: &egui::Context, doc: &Document, column: Column) -> Result<(), String> {
        let s = self.selection();
        if s.is_empty() {
            return Err("No hay bytes seleccionados".into());
        }
        let limit = match column {
            Column::Hex => COPY_WARN_BYTES / 3,
            Column::Text => COPY_WARN_BYTES,
        };
        if s.end - s.start > limit {
            return Err(format!(
                "La selección es demasiado grande para copiarla ({} bytes como máximo)",
                limit
            ));
        }
        if let Some(t) = self.selection_text(doc, column) {
            ctx.copy_text(t);
        }
        Ok(())
    }

    /// Pastes clipboard text: hex digits in the hex column, the text's UTF-8
    /// bytes in the text column.
    pub fn paste(&mut self, doc: &mut Document, text: &str) -> Result<(), String> {
        let bytes = match self.column {
            Column::Hex => parse_hex(text).ok_or_else(|| {
                "El portapapeles no contiene bytes en hexadecimal (p. ej. «DE AD BE EF»)"
                    .to_string()
            })?,
            Column::Text => text.as_bytes().to_vec(),
        };
        self.write_bytes(doc, &bytes)
    }

    // ------------------------------------------------------------------
    // Byte search
    // ------------------------------------------------------------------

    /// Starts searching `pattern` (`None` = any byte, the `??` of the
    /// find dialog) forward from after the caret, wrapping around once,
    /// in the background.
    pub fn start_find(&mut self, doc: &mut Document, pattern: Vec<Option<u8>>) {
        if pattern.is_empty() {
            return;
        }
        let len = doc.byte_len();
        let from = if self.selection().is_empty() {
            self.caret
        } else {
            self.selection().start + 1
        }
        .min(len);
        let snap = doc.snapshot();
        let cancel = Arc::new(AtomicBool::new(false));
        let scanned = Arc::new(AtomicU64::new(0));
        let result = Arc::new(Mutex::new(None));
        let (c, s, r, p) = (
            Arc::clone(&cancel),
            Arc::clone(&scanned),
            Arc::clone(&result),
            pattern.clone(),
        );
        std::thread::spawn(move || {
            let found = find_bytes(&snap, &p, from, &c, &s);
            if let Ok(mut slot) = r.lock() {
                *slot = Some(found);
            }
        });
        self.find = Some(FindJob {
            cancel,
            scanned,
            result,
            len,
            pattern_len: pattern.len() as u64,
        });
        self.last_pattern = pattern;
    }

    /// Integrates a finished search: selects the match. Returns a message.
    pub fn poll_find(&mut self, doc: &Document) -> Option<String> {
        let job = self.find.as_ref()?;
        let res = job.result.lock().ok()?.take()?;
        let n = job.pattern_len;
        self.find = None;
        Some(match res {
            Some(at) if at + n <= doc.byte_len() => {
                self.select(at..at + n);
                format!("Encontrado en el desplazamiento 0x{at:X} ({at})")
            }
            _ => "No se encontró la secuencia de bytes".to_string(),
        })
    }

    // ------------------------------------------------------------------
    // UI
    // ------------------------------------------------------------------

    pub fn show(&mut self, ui: &mut Ui, doc: &mut Document, cfg: &HexConfig) -> HexOutput {
        let mut out = HexOutput::default();
        let ctx = ui.ctx().clone();
        let id = Self::id(cfg.pane);
        if let Some(m) = self.poll_find(doc) {
            out.message = Some(m);
        }
        if self.find.is_some() {
            ctx.request_repaint_after(Duration::from_millis(60));
        }
        let font = FontId::monospace(cfg.font_size);
        let (row_h, char_w) = ctx.fonts_mut(|f| (f.row_height(&font), f.glyph_width(&font, 'M')));
        let rect = ui.available_rect_before_wrap();
        ui.allocate_rect(rect, Sense::hover());
        let len = doc.byte_len();
        self.clamp(len);
        // One more row for the caret after the last byte.
        let total_rows = len / ROW + 1;
        let off_digits = hex_digits(len).max(8) as f32;
        let x_off = rect.left() + PAD;
        let x_hex = x_off + (off_digits + 2.0) * char_w;
        let hex_w = (ROW as f32 * 3.0 + 1.0) * char_w;
        let x_txt = x_hex + hex_w + 2.0 * char_w;
        let text_rect = Rect::from_min_max(rect.min, pos2(rect.right() - SCROLLBAR, rect.bottom()));
        let vbar = Rect::from_min_max(pos2(text_rect.right(), rect.top()), rect.max);
        self.page_rows = ((text_rect.height() / row_h).floor() as u64).max(1);
        let header_h = row_h;
        let body_top = text_rect.top() + header_h;
        let vis_rows = (((text_rect.bottom() - body_top) / row_h).floor() as u64).max(1);

        let resp = ui.interact(text_rect, id, Sense::click_and_drag());
        if cfg.passive {
            out.activated = cfg.interactive && (resp.clicked() || resp.drag_started());
        } else if cfg.request_focus || resp.clicked() || resp.drag_started() {
            resp.request_focus();
        }
        let focused = resp.has_focus() && cfg.interactive && !cfg.passive;
        if focused {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    id,
                    EventFilter {
                        tab: true,
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        escape: false,
                    },
                )
            });
        }
        if resp.hovered() {
            ctx.set_cursor_icon(CursorIcon::Text);
        }

        // Wheel.
        if ui.rect_contains_pointer(rect) {
            let dy = ui.input(|i| i.smooth_scroll_delta.y);
            if dy != 0.0 {
                self.wheel_px -= dy;
                let rows = (self.wheel_px / row_h).trunc();
                self.wheel_px -= rows * row_h;
                self.top = step(self.top, rows as i64, total_rows);
            }
        }

        // Scrollbar.
        let vresp = ui.interact(vbar, id.with("vbar"), Sense::click_and_drag());
        let max_top = total_rows.saturating_sub(vis_rows);
        let frac = if max_top == 0 {
            0.0
        } else {
            self.top as f64 / max_top as f64
        };
        let (toff, tlen) = scroll::thumb(vbar.height(), frac, vis_rows as f64, total_rows as f64);
        if vresp.is_pointer_button_down_on() {
            if let Some(p) = vresp.interact_pointer_pos() {
                let grab = *self.vbar_grab.get_or_insert_with(|| {
                    let t0 = vbar.top() + toff;
                    if (t0..=t0 + tlen).contains(&p.y) {
                        p.y - t0
                    } else {
                        tlen / 2.0
                    }
                });
                let f = scroll::fraction_for_thumb(vbar.height(), tlen, p.y - grab - vbar.top());
                self.top = (f * max_top as f64).round() as u64;
            }
        } else {
            self.vbar_grab = None;
        }

        // Mouse.
        let hit = |p: egui::Pos2, top: u64| -> Option<(u64, Column)> {
            if p.y < body_top {
                return None;
            }
            let row = top + ((p.y - body_top) / row_h).floor() as u64;
            let (col, column) = if p.x >= x_txt - char_w {
                (
                    ((p.x - x_txt) / char_w).floor().max(0.0) as u64,
                    Column::Text,
                )
            } else {
                let rel = ((p.x - x_hex) / char_w).max(0.0);
                // "XX " cells plus one gap after byte 8.
                let rel = if rel >= 8.0 * 3.0 { rel - 1.0 } else { rel };
                ((rel / 3.0).floor() as u64, Column::Hex)
            };
            Some(((row * ROW + col.min(ROW - 1)).min(len), column))
        };
        if cfg.interactive && !cfg.passive {
            if let Some(p) = resp.interact_pointer_pos() {
                let pressed = ui.input(|i| i.pointer.primary_pressed());
                let shift = ui.input(|i| i.modifiers.shift);
                if let Some((off, column)) = hit(p, self.top) {
                    if pressed && resp.contains_pointer() && !resp.dragged() {
                        self.column = column;
                        if shift {
                            self.caret = off;
                        } else {
                            self.press = Some(off);
                            self.move_to(off, false, len);
                        }
                        self.low = false;
                    } else if resp.dragged() {
                        if let Some(a) = self.press {
                            if off >= a {
                                self.anchor = a;
                                self.caret = (off + 1).min(len);
                            } else {
                                self.anchor = (a + 1).min(len);
                                self.caret = off;
                            }
                        }
                        if p.y < body_top {
                            self.top = self.top.saturating_sub(1);
                        } else if p.y > text_rect.bottom() {
                            self.top = step(self.top, 1, total_rows);
                        }
                    }
                }
            }
            if !resp.dragged() && !resp.is_pointer_button_down_on() {
                self.press = None;
            }
        }

        // Keyboard.
        if focused {
            let events = ui.input(|i| i.events.clone());
            for ev in events {
                self.handle_event(&ctx, doc, ev, cfg.read_only, &mut out);
            }
        }

        // Keep the caret visible.
        let len = doc.byte_len();
        self.clamp(len);
        let total_rows = len / ROW + 1;
        if self.reveal {
            let row = self.caret / ROW;
            if row < self.top {
                self.top = row;
            } else if row >= self.top + vis_rows {
                self.top = row + 1 - vis_rows;
            }
            self.reveal = false;
        }
        self.top = self.top.min(total_rows.saturating_sub(vis_rows));

        self.paint(
            ui,
            doc,
            Geometry {
                rect: text_rect,
                body_top,
                row_h,
                char_w,
                x_off,
                x_hex,
                x_txt,
                vis_rows,
                off_digits: off_digits as usize,
                focused,
            },
            &font,
        );

        // Scrollbar paint.
        let painter = ui.painter_at(rect);
        let vis = ui.visuals();
        painter.rect_filled(vbar, 0.0, vis.extreme_bg_color);
        let max_top = total_rows.saturating_sub(vis_rows);
        let frac = if max_top == 0 {
            0.0
        } else {
            self.top as f64 / max_top as f64
        };
        let (toff, tlen) = scroll::thumb(vbar.height(), frac, vis_rows as f64, total_rows as f64);
        let col = if vresp.hovered() || vresp.is_pointer_button_down_on() {
            vis.widgets.hovered.bg_fill
        } else {
            vis.widgets.inactive.bg_fill
        };
        painter.rect_filled(
            Rect::from_min_size(
                pos2(vbar.left() + 2.0, vbar.top() + toff),
                vec2(vbar.width() - 4.0, tlen),
            ),
            4.0,
            col,
        );
        out
    }

    fn handle_event(
        &mut self,
        ctx: &egui::Context,
        doc: &mut Document,
        ev: Event,
        read_only: Option<&str>,
        out: &mut HexOutput,
    ) {
        let len = doc.byte_len();
        let edit = |r: Result<(), String>, out: &mut HexOutput| match r {
            Ok(()) => out.edited = true,
            Err(e) => out.message = Some(e),
        };
        let blocked = |out: &mut HexOutput| {
            if let Some(r) = read_only {
                out.message = Some(r.to_string());
                true
            } else {
                false
            }
        };
        match ev {
            Event::Text(t) => {
                if blocked(out) {
                    return;
                }
                match self.column {
                    Column::Hex => {
                        for c in t.chars() {
                            match c.to_digit(16) {
                                Some(d) => {
                                    let r = self.type_nibble(doc, d as u8);
                                    edit(r, out);
                                }
                                None if c != ' ' => {
                                    out.message = Some(
                                        "En la columna hexadecimal solo se escriben dígitos 0-9 y A-F (Tab cambia a la columna de texto)"
                                            .into(),
                                    );
                                }
                                None => {}
                            }
                        }
                    }
                    Column::Text => {
                        let r = self.write_bytes(doc, t.as_bytes());
                        edit(r, out);
                    }
                }
            }
            Event::Copy => {
                if let Err(e) = self.copy(ctx, doc, self.column) {
                    out.message = Some(e);
                }
            }
            Event::Cut => {
                if blocked(out) {
                    return;
                }
                match self.copy(ctx, doc, self.column) {
                    Ok(()) => {
                        let r = self.delete(doc, true);
                        edit(r, out);
                    }
                    Err(e) => out.message = Some(e),
                }
            }
            Event::Paste(t) => {
                if !blocked(out) {
                    let r = self.paste(doc, &t);
                    edit(r, out);
                }
            }
            Event::Key {
                key,
                pressed: true,
                modifiers: m,
                ..
            } => {
                let ext = m.shift;
                let page = self.page_rows.saturating_sub(2).max(1) * ROW;
                match key {
                    Key::ArrowLeft => self.move_to(self.caret.saturating_sub(1), ext, len),
                    Key::ArrowRight => self.move_to(self.caret + 1, ext, len),
                    Key::ArrowUp => self.move_to(self.caret.saturating_sub(ROW), ext, len),
                    Key::ArrowDown => self.move_to(self.caret + ROW, ext, len),
                    Key::PageUp => self.move_to(self.caret.saturating_sub(page), ext, len),
                    Key::PageDown => self.move_to(self.caret + page, ext, len),
                    Key::Home if m.command => self.move_to(0, ext, len),
                    Key::End if m.command => self.move_to(len, ext, len),
                    Key::Home => self.move_to(self.caret / ROW * ROW, ext, len),
                    Key::End => self.move_to((self.caret / ROW * ROW + ROW - 1).min(len), ext, len),
                    Key::Tab => {
                        self.column = match self.column {
                            Column::Hex => Column::Text,
                            Column::Text => Column::Hex,
                        };
                        self.low = false;
                    }
                    Key::Insert if m.is_none() => self.insert = !self.insert,
                    Key::Delete | Key::Backspace if m.is_none() || m.shift => {
                        if !blocked(out) {
                            let r = self.delete(doc, key == Key::Delete);
                            edit(r, out);
                        }
                    }
                    Key::A if m.command => {
                        self.anchor = 0;
                        self.caret = len;
                    }
                    Key::Z if m.command && !m.shift => {
                        if !blocked(out) && self.undo_redo(doc, false) {
                            out.edited = true;
                        }
                    }
                    Key::Y if m.command => {
                        if !blocked(out) && self.undo_redo(doc, true) {
                            out.edited = true;
                        }
                    }
                    Key::Z if m.command && m.shift => {
                        if !blocked(out) && self.undo_redo(doc, true) {
                            out.edited = true;
                        }
                    }
                    Key::Escape => {
                        self.anchor = self.caret;
                        self.find = None;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn paint(&self, ui: &Ui, doc: &Document, g: Geometry, font: &FontId) {
        let vis = ui.visuals();
        let painter = ui.painter_at(g.rect);
        painter.rect_filled(g.rect, 0.0, vis.extreme_bg_color);
        let fg = vis.text_color();
        let dim = vis.weak_text_color();
        let sel_col = vis.selection.bg_fill;
        let caret_col = vis.text_cursor.stroke.color;
        let zero_col = dim;
        // Header.
        let mut head = String::new();
        for i in 0..ROW {
            if i == 8 {
                head.push(' ');
            }
            head += &format!("{i:02X} ");
        }
        painter.text(
            pos2(g.x_hex, g.rect.top()),
            Align2::LEFT_TOP,
            head,
            font.clone(),
            dim,
        );
        painter.text(
            pos2(g.x_off, g.rect.top()),
            Align2::LEFT_TOP,
            "Desplaz.",
            font.clone(),
            dim,
        );
        painter.text(
            pos2(g.x_txt, g.rect.top()),
            Align2::LEFT_TOP,
            "Texto",
            font.clone(),
            dim,
        );
        painter.hline(
            g.rect.x_range(),
            g.body_top - 1.0,
            Stroke::new(1.0, vis.widgets.noninteractive.bg_stroke.color),
        );

        let len = doc.byte_len();
        let start = (self.top * ROW).min(len);
        let end = ((self.top + g.vis_rows) * ROW).min(len);
        let data = doc.bytes(start..end);
        let sel = self.selection();
        let hex_x =
            |col: u64| g.x_hex + (col as f32 * 3.0 + if col >= 8 { 1.0 } else { 0.0 }) * g.char_w;
        for r in 0..g.vis_rows {
            let row_off = (self.top + r) * ROW;
            if row_off > len {
                break;
            }
            let y = g.body_top + r as f32 * g.row_h;
            painter.text(
                pos2(g.x_off, y),
                Align2::LEFT_TOP,
                format!("{:0w$X}", row_off, w = g.off_digits),
                font.clone(),
                dim,
            );
            let i0 = (row_off - start) as usize;
            let row_bytes = &data[i0.min(data.len())..(i0 + ROW as usize).min(data.len())];
            let mut text_line = String::with_capacity(ROW as usize);
            for (c, &b) in row_bytes.iter().enumerate() {
                let off = row_off + c as u64;
                let x = hex_x(c as u64);
                if sel.contains(&off) {
                    painter.rect_filled(
                        Rect::from_min_size(pos2(x, y), vec2(2.0 * g.char_w, g.row_h)),
                        0.0,
                        sel_col,
                    );
                    painter.rect_filled(
                        Rect::from_min_size(
                            pos2(g.x_txt + c as f32 * g.char_w, y),
                            vec2(g.char_w, g.row_h),
                        ),
                        0.0,
                        sel_col,
                    );
                }
                painter.text(
                    pos2(x, y),
                    Align2::LEFT_TOP,
                    format!("{b:02X}"),
                    font.clone(),
                    if b == 0 { zero_col } else { fg },
                );
                text_line.push(if (0x20..0x7F).contains(&b) {
                    b as char
                } else {
                    '.'
                });
            }
            painter.text(
                pos2(g.x_txt, y),
                Align2::LEFT_TOP,
                text_line,
                font.clone(),
                fg,
            );
            // Caret.
            if self.caret / ROW == self.top + r {
                let c = self.caret % ROW;
                let hx = hex_x(c) + if self.low { g.char_w } else { 0.0 };
                let tx = g.x_txt + c as f32 * g.char_w;
                let (main, other) = match self.column {
                    Column::Hex => ((hx, 1.0), (tx, 1.0)),
                    Column::Text => ((tx, 1.0), (hex_x(c), 2.0)),
                };
                let w = if self.insert { 2.0 } else { g.char_w * main.1 };
                let col = if g.focused { caret_col } else { dim };
                if self.insert {
                    painter.rect_filled(
                        Rect::from_min_size(pos2(main.0, y), vec2(w, g.row_h)),
                        0.0,
                        col,
                    );
                } else {
                    painter.rect_stroke(
                        Rect::from_min_size(pos2(main.0, y), vec2(w, g.row_h)),
                        0.0,
                        Stroke::new(2.0, col),
                        egui::StrokeKind::Inside,
                    );
                }
                painter.rect_stroke(
                    Rect::from_min_size(pos2(other.0, y), vec2(g.char_w * other.1, g.row_h)),
                    0.0,
                    Stroke::new(1.0, dim),
                    egui::StrokeKind::Inside,
                );
            }
        }
    }
}

struct Geometry {
    rect: Rect,
    body_top: f32,
    row_h: f32,
    char_w: f32,
    x_off: f32,
    x_hex: f32,
    x_txt: f32,
    vis_rows: u64,
    off_digits: usize,
    focused: bool,
}

/// `top` moved by `n` rows, within `0..total`.
/// Why bytes cannot be edited in the hex view of `doc`: a document read
/// in another encoding shows its text converted to UTF-8, and saving
/// encodes it back, so bytes that are not valid text would be lost.
pub fn byte_edits_refused(doc: &Document) -> Option<String> {
    (!doc.is_binary() && doc.encoding() != myedit_core::Encoding::Utf8).then(|| {
        format!(
            "La vista hexadecimal muestra el texto convertido a UTF-8 (el archivo está en {}): editar bytes aquí se perdería al guardar. Usa «Reabrir como binario» para editar los bytes del archivo",
            doc.encoding().name()
        )
    })
}

/// What the hex view says when it opens on `doc`, if anything: offsets
/// are those of the text as converted, not of the file.
pub fn hex_notice(doc: &Document) -> Option<String> {
    if doc.is_binary() {
        return None;
    }
    if doc.encoding() != myedit_core::Encoding::Utf8 {
        return byte_edits_refused(doc);
    }
    doc.has_bom().then(|| {
        "Vista hexadecimal del texto: los desplazamientos no incluyen el BOM (3 bytes) del archivo; «Reabrir como binario» muestra el archivo tal cual".to_string()
    })
}

fn check_byte_edits(doc: &Document) -> Result<(), String> {
    byte_edits_refused(doc).map_or(Ok(()), Err)
}

fn step(top: u64, n: i64, total: u64) -> u64 {
    let t = if n >= 0 {
        top.saturating_add(n as u64)
    } else {
        top.saturating_sub(n.unsigned_abs())
    };
    t.min(total.saturating_sub(1))
}

/// Hex digits needed for offsets up to `n`.
fn hex_digits(n: u64) -> u32 {
    (64 - n.leading_zeros()).div_ceil(4).max(1)
}

/// A byte pattern as "4D 5A ?? 00".
pub fn pattern_string(p: &[Option<u8>]) -> String {
    p.iter()
        .map(|b| b.map_or_else(|| "??".to_string(), |b| format!("{b:02X}")))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parses a byte pattern: hex bytes as [`parse_hex`] plus `??` (or `?`
/// as a whole token) for any byte, e.g. "4D 5A ?? 00" or "4D5A??00".
pub fn parse_hex_pattern(text: &str) -> Option<Vec<Option<u8>>> {
    let mut out = Vec::new();
    for tok in text.split(|c: char| c.is_whitespace() || c == ',' || c == ';' || c == '-') {
        if tok.is_empty() {
            continue;
        }
        if tok == "?" {
            out.push(None);
            continue;
        }
        let t = tok
            .strip_prefix("0x")
            .or_else(|| tok.strip_prefix("0X"))
            .unwrap_or(tok);
        if t.len() % 2 != 0 {
            return None;
        }
        for i in (0..t.len()).step_by(2) {
            let pair = t.get(i..i + 2)?;
            if pair == "??" {
                out.push(None);
            } else {
                out.push(Some(u8::from_str_radix(pair, 16).ok()?));
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Bytes as "DE AD BE EF".
pub fn hex_string(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 3);
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 {
            s.push(' ');
        }
        s += &format!("{b:02X}");
    }
    s
}

/// Parses hex bytes ("DE AD be ef", "0xDE,0xAD", "DEADBEEF"); `None` when
/// the text is not whole hex bytes.
pub fn parse_hex(text: &str) -> Option<Vec<u8>> {
    let cleaned = text
        .split(|c: char| c.is_whitespace() || c == ',' || c == ';' || c == '-')
        .map(|t| {
            t.strip_prefix("0x")
                .or_else(|| t.strip_prefix("0X"))
                .unwrap_or(t)
        })
        .collect::<String>();
    if cleaned.is_empty() || cleaned.len() % 2 != 0 {
        return None;
    }
    (0..cleaned.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(cleaned.get(i..i + 2)?, 16).ok())
        .collect()
}

/// Parses an offset: decimal, or hex with `0x` / `h` / `$` (e.g. `0x1F`,
/// `1Fh`); a leading `+` / `-` is relative to `from`.
pub fn parse_offset(text: &str, from: u64) -> Option<u64> {
    let t = text.trim().replace(['_', ' ', '.'], "");
    let (rel, t) = match t.chars().next()? {
        '+' => (1i8, &t[1..]),
        '-' => (-1i8, &t[1..]),
        _ => (0i8, t.as_str()),
    };
    let lower = t.to_ascii_lowercase();
    let v = if let Some(h) = lower.strip_prefix("0x").or_else(|| lower.strip_prefix('$')) {
        u64::from_str_radix(h, 16).ok()?
    } else if let Some(h) = lower.strip_suffix('h') {
        u64::from_str_radix(h, 16).ok()?
    } else {
        lower.parse::<u64>().ok()?
    };
    match rel {
        1 => from.checked_add(v),
        -1 => from.checked_sub(v),
        _ => Some(v),
    }
}

/// First occurrence of `pat` (`None` = any byte) at or after `from`, then
/// from the start up to `from` (wrap around). Reads windows of
/// [`FIND_WINDOW`] bytes; with wildcards the longest run of literal bytes
/// is searched and every candidate checked against the whole pattern.
fn find_bytes(
    snap: &Snapshot,
    pat: &[Option<u8>],
    from: u64,
    cancel: &AtomicBool,
    scanned: &AtomicU64,
) -> Option<u64> {
    let len = snap.len();
    let n = pat.len() as u64;
    if n == 0 || n > len {
        return None;
    }
    // Longest literal run: (offset in the pattern, bytes).
    let (k, anchor) = {
        let (mut best, mut cur): ((usize, Vec<u8>), (usize, Vec<u8>)) =
            ((0, Vec::new()), (0, Vec::new()));
        for (i, b) in pat.iter().enumerate() {
            match b {
                Some(b) => {
                    if cur.1.is_empty() {
                        cur.0 = i;
                    }
                    cur.1.push(*b);
                    if cur.1.len() > best.1.len() {
                        best = cur.clone();
                    }
                }
                None => cur.1.clear(),
            }
        }
        best
    };
    if anchor.is_empty() {
        // Only wildcards: any position matches.
        return Some(if from + n <= len { from } else { 0 });
    }
    let (k, alen) = (k as u64, anchor.len() as u64);
    let whole = |at: u64| {
        snap.bytes(at..at + n)
            .iter()
            .zip(pat)
            .all(|(b, p)| p.is_none_or(|p| p == *b))
    };
    let finder = memchr::memmem::Finder::new(&anchor);
    let mut done = 0u64;
    let mut scan = |a: u64, b: u64| -> Option<Option<u64>> {
        // Matches starting in a..b.
        let mut ws = a;
        while ws < b {
            if cancel.load(Ordering::Relaxed) {
                return Some(None);
            }
            let we = (ws + FIND_WINDOW).min(b);
            // Anchors of the matches starting in ws..we.
            let read_end = (we + k + alen - 1).min(len);
            if ws + k < read_end {
                let hay = snap.bytes(ws + k..read_end);
                for i in finder.find_iter(&hay) {
                    let at = ws + i as u64;
                    if at >= we {
                        break;
                    }
                    if at + n <= len && whole(at) {
                        return Some(Some(at));
                    }
                }
            }
            done += we - ws;
            scanned.store(done, Ordering::Relaxed);
            ws = we;
        }
        None
    };
    if let Some(r) = scan(from, len) {
        return r;
    }
    scan(0, from.min(len)).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(d: &Document) -> Vec<u8> {
        d.bytes(0..d.byte_len()).into_owned()
    }

    fn binary_doc(bytes: &[u8]) -> (Document, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "myedit-hexview-{}-{}",
            std::process::id(),
            bytes.len()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("data.bin");
        std::fs::write(&p, bytes).unwrap();
        let d = Document::open_with(
            &p,
            &myedit_core::OpenOptions {
                binary: true,
                ..Default::default()
            },
        )
        .unwrap();
        (d, dir)
    }

    #[test]
    fn hex_editing_round_trips_binary_data() {
        let original: Vec<u8> = vec![0x00, 0xFF, 0xC3, 0x28, 0x7F, 0x80, 0x0A, 0x0D];
        let (mut d, dir) = binary_doc(&original);
        let mut h = HexView::at(0);
        // Overwrite byte 0 with 0xAB: two nibbles.
        h.type_nibble(&mut d, 0xA).unwrap();
        h.type_nibble(&mut d, 0xB).unwrap();
        assert_eq!(h.caret(), 1);
        // Insert 0x12 before byte 2 (0xC3).
        h.goto(&d, 2);
        h.insert = true;
        h.type_nibble(&mut d, 1).unwrap();
        h.type_nibble(&mut d, 2).unwrap();
        // Text column, insert "Z", overwrite mode writes over 0x28.
        h.column = Column::Text;
        h.write_bytes(&mut d, b"Z").unwrap();
        h.insert = false;
        h.write_bytes(&mut d, b"!").unwrap();
        // Delete the byte after it (0x28).
        h.delete(&mut d, true).unwrap();
        let got = all(&d);
        assert_eq!(
            got,
            vec![0xAB, 0xFF, 0x12, b'Z', b'!', 0x7F, 0x80, 0x0A, 0x0D],
            "{got:02X?}"
        );
        // Save and reread byte for byte.
        d.save_blocking().unwrap();
        assert_eq!(std::fs::read(dir.join("data.bin")).unwrap(), got);
        // Undo everything back to the original.
        while d.can_undo() {
            assert!(h.undo_redo(&mut d, false));
        }
        assert_eq!(all(&d), original);
        drop(d);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn copy_as_hex_or_text_and_paste_hex() {
        let mut d = Document::from_text("ABC\u{0}");
        let mut h = HexView::at(0);
        h.select(0..4);
        assert_eq!(
            h.selection_text(&d, Column::Hex).as_deref(),
            Some("41 42 43 00")
        );
        assert_eq!(
            h.selection_text(&d, Column::Text).as_deref(),
            Some("ABC\u{0}")
        );
        h.goto(&d, 1);
        h.paste(&mut d, "de ad").unwrap();
        assert_eq!(all(&d), vec![b'A', 0xDE, 0xAD, 0]);
        assert!(h.paste(&mut d, "xyz").is_err());
        h.column = Column::Text;
        h.insert = true;
        h.paste(&mut d, "hé").unwrap();
        assert_eq!(all(&d), vec![b'A', 0xDE, 0xAD, b'h', 0xC3, 0xA9, 0]);
    }

    #[test]
    fn typing_over_a_selection_is_one_undo_step() {
        let mut d = Document::from_text("0123456789");
        let mut h = HexView::at(2);
        h.insert = true;
        h.select(2..6);
        h.write_bytes(&mut d, b"AB").unwrap();
        assert_eq!(all(&d), b"01AB6789");
        d.undo();
        assert_eq!(all(&d), b"0123456789", "one step");
        h.select(2..6);
        h.type_nibble(&mut d, 0xF).unwrap();
        assert_eq!(all(&d), b"01\xF06789");
        d.undo();
        assert_eq!(all(&d), b"0123456789", "one step");
    }

    /// Two typed nibbles and an inserted text undo in three steps back to
    /// the file (as the views e2e script does).
    #[test]
    fn nibbles_and_text_undo_back_to_the_file() {
        let (mut d, _dir) = binary_doc(&[0u8; 16]);
        let mut h = HexView::at(0);
        h.type_nibble(&mut d, 4).unwrap();
        h.type_nibble(&mut d, 1).unwrap();
        h.insert = true;
        h.column = Column::Text;
        h.write_bytes(&mut d, b"Hi").unwrap();
        assert_eq!(&all(&d)[..4], &[0x41, b'H', b'i', 0]);
        for _ in 0..3 {
            assert!(h.undo_redo(&mut d, false));
        }
        assert_eq!(all(&d), vec![0u8; 16]);
        assert!(!d.is_dirty());
    }

    /// Text read in another encoding is shown converted: byte edits would
    /// be lost when it is encoded back, so they are refused (L2).
    #[test]
    fn byte_edits_refused_on_transcoded_text() {
        let dir = std::env::temp_dir().join(format!(
            "myedit-hex-l2-{}-{}",
            std::process::id(),
            crate::insert::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("latin1.txt");
        std::fs::write(&p, b"ma\xF1ana\n").unwrap();
        let mut d = Document::open_with(
            &p,
            &myedit_core::OpenOptions {
                encoding: Some(myedit_core::Encoding::Windows1252),
                ..Default::default()
            },
        )
        .unwrap();
        while d.load_state() != myedit_core::LoadState::Ready {
            d.poll();
        }
        assert!(hex_notice(&d).is_some());
        let before = all(&d);
        let mut h = HexView::at(0);
        assert!(h.write_bytes(&mut d, &[0xFF]).is_err());
        assert!(h.type_nibble(&mut d, 1).is_err());
        assert!(h.delete(&mut d, true).is_err());
        assert_eq!(all(&d), before);
        drop(d);
        let _ = std::fs::remove_dir_all(&dir);
        // UTF-8 with BOM: a notice, edits allowed; plain UTF-8: nothing.
        assert!(hex_notice(&Document::from_text("x")).is_none());
    }

    #[test]
    fn backspace_overwrite_moves_insert_deletes() {
        let mut d = Document::from_text("abcd");
        let mut h = HexView::at(2);
        h.delete(&mut d, false).unwrap();
        assert_eq!(all(&d), b"abcd");
        assert_eq!(h.caret(), 1);
        h.insert = true;
        h.delete(&mut d, false).unwrap();
        assert_eq!(all(&d), b"bcd");
        h.select(1..3);
        h.delete(&mut d, true).unwrap();
        assert_eq!(all(&d), b"b");
    }

    #[test]
    fn parses_hex_and_offsets() {
        assert_eq!(parse_hex("DE AD be ef"), Some(vec![0xDE, 0xAD, 0xBE, 0xEF]));
        assert_eq!(parse_hex("0x01,0x02"), Some(vec![1, 2]));
        assert_eq!(parse_hex("CAFE"), Some(vec![0xCA, 0xFE]));
        assert_eq!(parse_hex("ABC"), None);
        assert_eq!(parse_hex("zz"), None);
        assert_eq!(
            parse_hex_pattern("4D 5A ?? 00"),
            Some(vec![Some(0x4D), Some(0x5A), None, Some(0)])
        );
        assert_eq!(
            parse_hex_pattern("4d5a??00"),
            parse_hex_pattern("0x4D,0x5A,?,0x00")
        );
        assert_eq!(parse_hex_pattern("4D ?"), Some(vec![Some(0x4D), None]));
        assert_eq!(parse_hex_pattern("4D5"), None);
        assert_eq!(parse_hex_pattern("  "), None);
        assert_eq!(pattern_string(&[Some(0xDE), None]), "DE ??");
        assert_eq!(parse_hex(""), None);
        assert_eq!(parse_offset("0x10", 0), Some(16));
        assert_eq!(parse_offset("10h", 0), Some(16));
        assert_eq!(parse_offset("1 000", 0), Some(1000));
        assert_eq!(parse_offset("+0x10", 5), Some(21));
        assert_eq!(parse_offset("-10", 5), None);
        assert_eq!(parse_offset("x", 5), None);
        assert_eq!(hex_digits(0xFFFF_FFFF), 8);
        assert_eq!(hex_digits(0x1_0000_0000), 9);
    }

    #[test]
    fn byte_search_finds_across_windows_and_wraps() {
        let mut v = vec![0u8; (FIND_WINDOW as usize) + 10];
        let at = FIND_WINDOW as usize - 2; // straddles the window edge
        v[at..at + 4].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        v[3..7].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        let (mut d, dir) = binary_doc(&v);
        let snap = d.snapshot();
        let c = AtomicBool::new(false);
        let s = AtomicU64::new(0);
        let pat = [Some(0xDE), Some(0xAD), Some(0xBE), Some(0xEF)];
        assert_eq!(find_bytes(&snap, &pat, 4, &c, &s), Some(at as u64));
        assert_eq!(find_bytes(&snap, &pat, at as u64 + 1, &c, &s), Some(3));
        assert_eq!(find_bytes(&snap, &[Some(1), Some(2)], 0, &c, &s), None);
        // Wildcards, also across the window edge.
        let wild = [Some(0xDE), None, None, Some(0xEF)];
        assert_eq!(find_bytes(&snap, &wild, 4, &c, &s), Some(at as u64));
        let wild = [None, Some(0xAD), None];
        assert_eq!(find_bytes(&snap, &wild, 0, &c, &s), Some(3));
        assert_eq!(
            find_bytes(&snap, &[Some(0xDE), None, Some(0)], 0, &c, &s),
            None
        );
        assert_eq!(find_bytes(&snap, &[None, None], 5, &c, &s), Some(5));
        drop(snap);
        // Through the view: background job, selection of the match.
        let mut h = HexView::at(0);
        h.start_find(&mut d, pat.to_vec());
        let mut msg = None;
        for _ in 0..500 {
            msg = h.poll_find(&d);
            if msg.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(msg.is_some_and(|m| m.contains("0x3")));
        assert_eq!(h.selection(), 3..7);
        drop(d);
        let _ = std::fs::remove_dir_all(dir);
    }
}
