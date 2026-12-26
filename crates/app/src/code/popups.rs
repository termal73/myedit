//! Small popups next to the caret or the mouse: hover information,
//! signature help and the code actions list. Markdown from the servers is
//! shown as plain text with code blocks in the monospace font.

use std::time::Instant;

use eframe::egui::{self, Align2, Context, FontId, Id, Key, Modifiers, Pos2, RichText, Ui};
use myedit_lsp::types::{CodeAction, SignatureHelp};

/// Mouse rest time before a hover request.
pub const HOVER_DELAY_MS: u128 = 600;

/// Minimal Markdown: fenced code in monospace, `**bold**`/backticks
/// stripped, at most `max_lines` lines.
pub fn markdown(ui: &mut Ui, text: &str, mono: &FontId, max_lines: usize) {
    let mut in_code = false;
    let mut code = String::new();
    let mut para = String::new();
    let mut lines = 0;
    let flush_para = |ui: &mut Ui, para: &mut String| {
        let t = para.trim();
        if !t.is_empty() {
            let clean = t.replace("**", "").replace("__", "").replace('`', "");
            ui.label(clean);
        }
        para.clear();
    };
    for l in text.lines() {
        lines += 1;
        if lines > max_lines {
            para.push('…');
            break;
        }
        if l.trim_start().starts_with("```") {
            if in_code {
                ui.label(RichText::new(code.trim_end()).font(mono.clone()));
                code.clear();
            } else {
                flush_para(ui, &mut para);
            }
            in_code = !in_code;
            continue;
        }
        if in_code {
            code.push_str(l);
            code.push('\n');
        } else if l.trim().is_empty() {
            flush_para(ui, &mut para);
        } else if l.trim() == "---" {
            flush_para(ui, &mut para);
            ui.separator();
        } else {
            if !para.is_empty() {
                para.push('\n');
            }
            para.push_str(l);
        }
    }
    if !code.is_empty() {
        ui.label(RichText::new(code.trim_end()).font(mono.clone()));
    }
    flush_para(ui, &mut para);
}

/// Hover information on screen.
pub struct Hover {
    pub tab: u64,
    pub text: String,
    pub at: Pos2,
    /// Hide when the mouse leaves this offset range.
    pub range: std::ops::Range<u64>,
    /// Shown for the keyboard (Ctrl+Shift+I): not tied to the mouse.
    pub sticky: bool,
    /// Screen area of the popup last frame (the mouse may move onto it).
    pub rect: Option<egui::Rect>,
}

/// Tracks the mouse to decide when to ask for hover information.
#[derive(Default)]
pub struct HoverTracker {
    pub last: Option<u64>,
    pub since: Option<Instant>,
    pub requested: Option<u64>,
}

impl HoverTracker {
    /// The offset to ask about now, if the mouse rested long enough.
    pub fn update(&mut self, hovered: Option<u64>, now: Instant) -> Option<u64> {
        if hovered != self.last {
            self.last = hovered;
            self.since = Some(now);
            self.requested = None;
            return None;
        }
        let off = hovered?;
        if self.requested == Some(off) {
            return None;
        }
        if now.duration_since(self.since?).as_millis() >= HOVER_DELAY_MS {
            self.requested = Some(off);
            return Some(off);
        }
        None
    }
}

pub fn show_hover(ctx: &Context, h: &mut Hover, font_size: f32) -> bool {
    let mono = FontId::monospace((font_size * 0.9).max(9.0));
    let mut close = false;
    let r = egui::Area::new(Id::unique("code-hover"))
        .order(egui::Order::Foreground)
        .fixed_pos(h.at)
        .pivot(Align2::LEFT_BOTTOM)
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.set_max_width(620.0);
                egui::ScrollArea::vertical()
                    .max_height(320.0)
                    .show(ui, |ui| markdown(ui, &h.text, &mono, 60));
                if h.sticky && ui.small_button("Cerrar (Esc)").clicked() {
                    close = true;
                }
            });
        });
    h.rect = Some(r.response.rect);
    close
}

pub struct Signature {
    pub tab: u64,
    pub help: SignatureHelp,
}

pub fn show_signature(ctx: &Context, s: &Signature, caret: egui::Rect, font_size: f32) {
    let mono = FontId::monospace((font_size * 0.95).max(9.0));
    let Some(sig) = s.help.signatures.get(s.help.active) else {
        return;
    };
    egui::Area::new(Id::unique("code-signature"))
        .order(egui::Order::Foreground)
        .fixed_pos(Pos2::new(caret.left(), caret.top() - 2.0))
        .pivot(Align2::LEFT_BOTTOM)
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.set_max_width(640.0);
                let active = sig.active_param.and_then(|i| sig.params.get(i)).cloned();
                let mut job = egui::text::LayoutJob::default();
                let normal = egui::TextFormat::simple(mono.clone(), ui.visuals().text_color());
                let mut strong = normal.clone();
                strong.color = ui.visuals().strong_text_color();
                strong.underline = egui::Stroke::new(1.0, ui.visuals().strong_text_color());
                match active {
                    Some(r) if r.end <= sig.label.len() => {
                        job.append(&sig.label[..r.start], 0.0, normal.clone());
                        job.append(&sig.label[r.clone()], 0.0, strong);
                        job.append(&sig.label[r.end..], 0.0, normal);
                    }
                    _ => job.append(&sig.label, 0.0, normal),
                }
                ui.label(job);
                if let Some(d) = &sig.documentation {
                    markdown(ui, d, &mono, 8);
                }
                if s.help.signatures.len() > 1 {
                    ui.label(
                        RichText::new(format!(
                            "{} de {}",
                            s.help.active + 1,
                            s.help.signatures.len()
                        ))
                        .small()
                        .weak(),
                    );
                }
            });
        });
}

pub struct Actions {
    pub tab: u64,
    pub server: usize,
    pub list: Vec<CodeAction>,
    pub sel: usize,
}

pub enum ActionPick {
    Run(usize),
    Close,
}

impl Actions {
    pub fn handle_keys(&mut self, ctx: &Context) -> Option<ActionPick> {
        let n = self.list.len();
        let mut r = None;
        ctx.input_mut(|i| {
            if i.consume_key(Modifiers::NONE, Key::Escape) {
                r = Some(ActionPick::Close);
            } else if n > 0 && i.consume_key(Modifiers::NONE, Key::ArrowDown) {
                self.sel = (self.sel + 1) % n;
            } else if n > 0 && i.consume_key(Modifiers::NONE, Key::ArrowUp) {
                self.sel = (self.sel + n - 1) % n;
            } else if n > 0 && i.consume_key(Modifiers::NONE, Key::Enter) {
                r = Some(ActionPick::Run(self.sel));
            }
        });
        r
    }

    pub fn show(&mut self, ctx: &Context, caret: egui::Rect) -> Option<ActionPick> {
        let mut r = None;
        egui::Area::new(Id::unique("code-actions"))
            .order(egui::Order::Foreground)
            .fixed_pos(Pos2::new(caret.left(), caret.bottom() + 2.0))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.label(RichText::new("Acciones de código").strong());
                    if self.list.is_empty() {
                        ui.label(RichText::new("No hay acciones disponibles aquí").weak());
                    }
                    for (i, a) in self.list.iter().enumerate() {
                        let mut t = a.title.clone();
                        if a.preferred {
                            t = format!("★ {t}");
                        }
                        let enabled = a.disabled.is_none();
                        let resp = ui
                            .add_enabled(enabled, egui::Button::selectable(i == self.sel, t))
                            .on_disabled_hover_text(a.disabled.clone().unwrap_or_default());
                        if resp.clicked() {
                            r = Some(ActionPick::Run(i));
                        }
                    }
                });
            });
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hover_waits_for_the_mouse_to_rest() {
        let mut t = HoverTracker::default();
        let t0 = Instant::now();
        assert_eq!(t.update(Some(5), t0), None);
        assert_eq!(t.update(Some(5), t0), None);
        let later = t0 + std::time::Duration::from_millis(700);
        assert_eq!(t.update(Some(5), later), Some(5));
        assert_eq!(t.update(Some(5), later), None, "only once");
        assert_eq!(t.update(Some(6), later), None, "moved: wait again");
        assert_eq!(t.update(None, later), None);
    }
}
