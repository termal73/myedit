//! Views of the documents: split window (two editors of one document),
//! up to four tab groups (columns, rows, tiled or cascaded), and the hex /
//! binary view of a tab.
//!
//! Child module of `app`. Model:
//!
//! * A [`super::Tab`] has one `Document` and its active [`Editor`]
//!   (`tab.ed`: every command, find, transform... works on it). A split adds
//!   a second, passive editor ([`Split::other`]) with its own selections and
//!   scroll; clicking it (or `F6`) swaps the two, so `tab.ed` is always the
//!   pane with the keyboard. Edits made through the active pane are mapped
//!   into the passive one with the document's change log
//!   ([`Editor::follow_edits`]).
//! * Each tab belongs to a group (0 to [`MAX_GROUPS`] - 1, numbered
//!   without gaps). The active tab's group has the keyboard; every other
//!   group shows its last active tab passively. The compare view (diff)
//!   uses groups 0 and 1.
//! * `tab.view.hex` replaces the text view of the tab by a [`HexView`].
//!
//! Every pane is virtualised (the editor and the hex view read only their
//! visible rows), so splits and groups work the same on huge files.

use std::path::Path;

use eframe::egui::{
    self, pos2, Button, Context, CursorIcon, Rect, RichText, Sense, Stroke, TextEdit, Ui, UiBuilder,
};
use myedit_core::Document;

use super::app_commands::AppRegistry;
use super::MyEditApp;
use crate::commands::{Command, Menu};
use crate::editor::{Editor, EditorOutput, ViewConfig};
use crate::hexview::{self, Column, HexConfig, HexView};
use crate::settings::{GroupArrangement, WindowLayout};

/// Most tab groups.
pub(super) const MAX_GROUPS: usize = 4;
/// Horizontal step of the cascaded tab strips.
const CASCADE_STEP: f32 = 18.0;

/// Height of a tab group's own tab strip.
const STRIP_H: f32 = 26.0;
/// Thickness of the draggable dividers.
const DIVIDER: f32 = 6.0;
/// Bytes sniffed for NUL to tell binary files.
const SNIFF: usize = 64 << 10;

/// View state of one tab.
#[derive(Default)]
pub(super) struct TabView {
    /// Tab group (0 is the first one).
    pub group: u8,
    pub split: Option<Split>,
    pub hex: Option<HexView>,
}

impl TabView {
    pub fn in_group(group: u8) -> TabView {
        TabView {
            group,
            ..TabView::default()
        }
    }
}

/// The second editor of a split window.
pub(super) struct Split {
    /// The passive pane (the active one is `tab.ed`).
    pub other: Editor,
    /// Side by side (vertical divider); otherwise one above the other.
    pub vertical: bool,
    /// Share of the first (top / left) pane.
    pub ratio: f32,
    /// `tab.ed` is shown in the second (bottom / right) pane.
    pub active_second: bool,
    /// Document version `other` is in sync with.
    pub seen: u64,
    /// Scroll of the active pane last frame (synchronised scrolling).
    last_scroll: (u64, f32),
    /// The passive pane's hex view while the tab is in the hex view (the
    /// active one is `tab.view.hex`); made on first use.
    pub hex_other: Option<HexView>,
}

impl Split {
    /// A split put back from a session.
    pub fn restored(
        other: Editor,
        vertical: bool,
        ratio: f32,
        active_second: bool,
        seen: u64,
        last_scroll: (u64, f32),
    ) -> Split {
        Split {
            other,
            vertical,
            ratio: ratio.clamp(0.1, 0.9),
            active_second,
            seen,
            last_scroll,
            hex_other: None,
        }
    }
}

/// App-wide view state.
#[derive(Default)]
pub(super) struct ViewsState {
    /// Last active tab (id) of each group.
    pub last_in_group: [Option<u64>; MAX_GROUPS],
    dialog: Option<ViewDialog>,
}

/// Dialogs of the hex view and the window layouts.
enum ViewDialog {
    Layouts {
        name: String,
        focus: bool,
    },
    GotoOffset {
        input: String,
        error: Option<String>,
        focus: bool,
    },
    FindBytes {
        input: String,
        as_text: bool,
        error: Option<String>,
        focus: bool,
    },
}

/// What a click on a passive view asks for.
enum Activate {
    /// Swap the panes of the active tab's split.
    Pane,
    /// Make tab `idx` active (and swap its panes if `pane`).
    Tab(usize, bool),
}

/// True if the file looks binary: NUL bytes in its first 64 KiB and not
/// UTF-16 (whose ASCII text is full of NULs).
pub(super) fn sniff_binary(path: &Path) -> bool {
    use std::io::Read;
    if cfg!(unix) && !path.is_file() {
        return false; // a FIFO would block here
    }
    let Ok(f) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = Vec::with_capacity(SNIFF);
    if f.take(SNIFF as u64).read_to_end(&mut head).is_err() {
        return false;
    }
    looks_binary(&head)
}

fn looks_binary(head: &[u8]) -> bool {
    if !head.contains(&0) {
        return false;
    }
    let (enc, _, _) = myedit_core::detect_encoding(head);
    !matches!(
        enc,
        myedit_core::Encoding::Utf16Le | myedit_core::Encoding::Utf16Be
    )
}

impl MyEditApp {
    // ------------------------------------------------------------------
    // Queries
    // ------------------------------------------------------------------

    /// Group of the active tab.
    pub(super) fn active_group(&self) -> u8 {
        self.tabs[self.active].view.group
    }

    /// Tab shown in group `g`, if the group has tabs.
    pub(super) fn group_visible(&self, g: u8) -> Option<usize> {
        if self.active_group() == g {
            return Some(self.active);
        }
        self.views.last_in_group[g as usize]
            .and_then(|id| self.tab_index(id))
            .filter(|&i| self.tabs[i].view.group == g)
            .or_else(|| self.tabs.iter().position(|t| t.view.group == g))
    }

    /// More than one tab group has tabs.
    pub(super) fn groups_shown(&self) -> bool {
        self.group_count() > 1
    }

    /// Number of tab groups (they are numbered without gaps).
    pub(super) fn group_count(&self) -> usize {
        self.tabs
            .iter()
            .map(|t| t.view.group as usize + 1)
            .max()
            .unwrap_or(1)
    }

    /// The group after the active one (the other one with two groups).
    pub(super) fn other_group(&self) -> u8 {
        ((self.active_group() as usize + 1) % self.group_count().max(1)) as u8
    }

    /// An editor or hex view of the app has the keyboard focus.
    pub(super) fn view_focused(ctx: &Context) -> bool {
        Editor::any_focused(ctx)
    }

    fn has_split(&self) -> bool {
        self.tabs[self.active].view.split.is_some()
    }

    fn has_hex(&self) -> bool {
        self.tabs[self.active].view.hex.is_some()
    }

    // ------------------------------------------------------------------
    // Actions
    // ------------------------------------------------------------------

    pub(super) fn split_active(&mut self, vertical: bool) {
        let ratio = self.settings.views.split_ratio.clamp(0.1, 0.9);
        let t = &mut self.tabs[self.active];
        if let Some(s) = &mut t.view.split {
            s.vertical = vertical;
        } else {
            let mut other = Editor::default();
            let c = t.ed.caret();
            other.set_caret(&mut t.doc, c, false);
            let (line, x) = t.ed.scroll_pos();
            other.set_scroll_pos(line, x);
            t.view.split = Some(Split {
                other,
                vertical,
                ratio,
                active_second: false,
                seen: t.doc.version(),
                last_scroll: t.ed.scroll_pos(),
                hex_other: None,
            });
        }
        self.focus_editor = true;
    }

    pub(super) fn unsplit_active(&mut self) {
        self.tabs[self.active].view.split = None;
        self.focus_editor = true;
    }

    /// F6: the other pane of the split, else the next tab group.
    pub(super) fn next_pane(&mut self) {
        if self.has_split() {
            self.swap_panes(self.active);
        } else if self.groups_shown() {
            let other = self.other_group();
            if let Some(i) = self.group_visible(other) {
                self.active = i;
                self.on_tab_switch();
            }
        }
        self.focus_editor = true;
    }

    /// Makes the passive pane of tab `idx` the active one.
    fn swap_panes(&mut self, idx: usize) {
        let t = &mut self.tabs[idx];
        if let Some(s) = &mut t.view.split {
            if let (Some(h), Some(o)) = (&mut t.view.hex, &mut s.hex_other) {
                std::mem::swap(h, o);
            }
            s.other.follow_edits(&t.doc, s.seen);
            std::mem::swap(&mut t.ed, &mut s.other);
            s.active_second = !s.active_second;
            s.seen = t.doc.version();
            s.last_scroll = t.ed.scroll_pos();
            t.doc.break_undo_coalescing();
        }
        self.focus_editor = true;
    }

    /// The active tab to the next group (a second group when there is
    /// only one).
    pub(super) fn move_to_other_group(&mut self) {
        let g = self.active_group();
        let target = if self.groups_shown() {
            self.other_group()
        } else {
            1
        };
        self.views.last_in_group[g as usize] = None;
        self.tabs[self.active].view.group = target;
        self.normalize_groups();
        self.focus_editor = true;
    }

    /// The active tab to a group of its own, after the others.
    pub(super) fn move_to_new_group(&mut self) {
        let n = self.group_count();
        if n >= MAX_GROUPS || self.tabs.len() < 2 {
            return;
        }
        let g = self.active_group();
        self.views.last_in_group[g as usize] = None;
        self.tabs[self.active].view.group = n as u8;
        self.normalize_groups();
        self.focus_editor = true;
    }

    /// All tabs back in one group.
    pub(super) fn join_groups(&mut self) {
        for t in &mut self.tabs {
            t.view.group = 0;
        }
        self.views.last_in_group = [None; MAX_GROUPS];
        self.focus_editor = true;
    }

    /// Renumbers the groups without gaps (an emptied group disappears and
    /// the ones after it move down), keeping their order.
    pub(super) fn normalize_groups(&mut self) {
        let mut used = [false; MAX_GROUPS];
        for t in &mut self.tabs {
            t.view.group = t.view.group.min(MAX_GROUPS as u8 - 1);
            used[t.view.group as usize] = true;
        }
        let mut map = [0u8; MAX_GROUPS];
        let mut next = 0u8;
        for g in 0..MAX_GROUPS {
            map[g] = next;
            if used[g] {
                next += 1;
            }
        }
        if (0..MAX_GROUPS).all(|g| !used[g] || map[g] == g as u8) {
            return;
        }
        let mut last = [None; MAX_GROUPS];
        for g in 0..MAX_GROUPS {
            if used[g] {
                last[map[g] as usize] = self.views.last_in_group[g];
            }
        }
        self.views.last_in_group = last;
        for t in &mut self.tabs {
            t.view.group = map[t.view.group as usize];
        }
    }

    /// Makes `n` groups (1..=MAX_GROUPS, at most one per tab): extra groups
    /// are merged into the last one kept; missing ones take the last tab
    /// of the biggest group.
    pub(super) fn set_group_count(&mut self, n: usize) {
        let n = n.clamp(1, MAX_GROUPS).min(self.tabs.len().max(1));
        for t in &mut self.tabs {
            if t.view.group as usize >= n {
                t.view.group = n as u8 - 1;
            }
        }
        self.normalize_groups();
        while self.group_count() < n {
            let count = self.group_count();
            let mut sizes = vec![0usize; count];
            for t in &self.tabs {
                sizes[t.view.group as usize] += 1;
            }
            let Some(big) = (0..count)
                .filter(|&g| sizes[g] > 1)
                .max_by_key(|&g| sizes[g])
            else {
                break;
            };
            // The last tab of that group that is not the active one.
            let Some(i) = (0..self.tabs.len())
                .rev()
                .find(|&i| self.tabs[i].view.group as usize == big && i != self.active)
            else {
                break;
            };
            self.tabs[i].view.group = count as u8;
        }
        self.focus_editor = true;
    }

    /// How the groups share the window (a setting).
    pub(super) fn set_arrangement(&mut self, ctx: &Context, a: GroupArrangement) {
        self.settings.views.arrangement = a;
        self.mark_settings(ctx.input(|i| i.time));
        self.focus_editor = true;
    }

    pub(super) fn toggle_hex(&mut self) {
        let t = &mut self.tabs[self.active];
        match t.view.hex.take() {
            Some(h) => {
                if let Some(s) = &mut t.view.split {
                    s.hex_other = None;
                }
                // Back to text: caret on the hex caret (at a character
                // boundary), the rest of the text view mapped through the
                // byte edits.
                let c = t.doc.floor_char_boundary(h.caret());
                t.ed.set_caret(&mut t.doc, c, false);
            }
            None => {
                if let Some(n) = crate::hexview::hex_notice(&t.doc) {
                    self.set_message(n);
                }
                let t = &mut self.tabs[self.active];
                let mut h = HexView::at(t.ed.caret());
                let s = t.ed.selection();
                if !s.is_empty() {
                    h.select(s);
                }
                t.view.hex = Some(h);
            }
        }
        self.focus_editor = true;
    }

    /// Reopens the active tab's file as raw bytes (hex view) or as text.
    pub(super) fn reopen_active(&mut self, binary: bool) {
        let t = &self.tabs[self.active];
        let Some(path) = t.doc.path().map(Path::to_path_buf) else {
            self.set_message("El documento no tiene archivo");
            return;
        };
        if t.doc.is_dirty() {
            self.set_message("Guarda o descarta los cambios antes de reabrir el archivo");
            return;
        }
        if t.doc.is_saving() {
            self.set_message(super::RELOAD_WHILE_SAVING);
            return;
        }
        let opts = myedit_core::OpenOptions {
            read_mode: self.settings.large_file_reads.read_mode(),
            binary,
            ..Default::default()
        };
        match Document::open_with(&path, &opts) {
            Ok(doc) => {
                let t = &mut self.tabs[self.active];
                // Versions continue: every view of the old content (folds,
                // highlighting, bookmarks, the split pane) sees a change.
                t.doc.replace_with(doc);
                t.ed.reset(&t.doc);
                t.clear_matches();
                if let Some(s) = &mut t.view.split {
                    s.other.reset(&t.doc);
                    s.seen = t.doc.version();
                }
                t.view.hex = binary.then(|| HexView::at(0));
                self.set_message(if binary {
                    "Reabierto como binario (vista hexadecimal)"
                } else {
                    "Reabierto como texto"
                });
            }
            Err(e) => self
                .errors
                .push_back(format!("No se pudo reabrir «{}»:\n{e}", path.display())),
        }
        self.focus_editor = true;
    }

    /// "Abrir como binario…": picks files and opens them in the hex view.
    fn open_binary_dialog(&mut self) {
        let mut d = rfd::FileDialog::new().set_title("Abrir como binario");
        if let Some(dir) = self.tabs[self.active].doc.path().and_then(|p| p.parent()) {
            d = d.set_directory(dir);
        }
        if let Some(files) = d.pick_files() {
            for f in files {
                self.open_path_as(f, Some(true));
            }
        }
    }

    /// After a file opened in tab `idx`: binary files go to the hex view.
    pub(super) fn after_open(&mut self, idx: usize, binary: bool, sniffed: bool) {
        if binary {
            self.tabs[idx].view.hex = Some(HexView::at(0));
            if sniffed {
                self.set_message(
                    "El archivo contiene bytes NUL: se abre como binario en vista hexadecimal (Archivo › Reabrir como texto para verlo como texto)",
                );
            }
        }
    }

    /// Whether `path` should open as binary: `forced`, or sniffed when
    /// "abrir binarios en hexadecimal" is on. Returns (binary, sniffed).
    pub(super) fn open_as_binary(&self, path: &Path, forced: Option<bool>) -> (bool, bool) {
        match forced {
            Some(b) => (b, false),
            None => {
                let b = self.settings.views.hex_for_binary && sniff_binary(path);
                (b, b)
            }
        }
    }

    // ------------------------------------------------------------------
    // Status bar
    // ------------------------------------------------------------------

    /// Status bar text of the hex view of the active tab.
    pub(super) fn hex_status(&self) -> Option<String> {
        let t = &self.tabs[self.active];
        let h = t.view.hex.as_ref()?;
        let c = h.caret();
        let mut s = format!(
            "HEX {} · Desplaz. 0x{c:X} ({})",
            if h.insert { "INS" } else { "SOB" },
            crate::format::num(c)
        );
        let sel = h.selection();
        if !sel.is_empty() {
            s += &format!(" · Sel: {} bytes", crate::format::num(sel.end - sel.start));
        }
        if let Some(p) = h.search_progress() {
            s += &format!(" · Buscando… {:.0} %", p * 100.0);
        }
        if !t.doc.is_binary() && t.doc.encoding() != myedit_core::Encoding::Utf8 {
            s += &format!(
                " · bytes UTF-8 en memoria (archivo {})",
                t.doc.encoding().name()
            );
        }
        Some(s)
    }

    // ------------------------------------------------------------------
    // Layout of the central area
    // ------------------------------------------------------------------

    /// Draws the tab groups, splits and hex views in the central area and
    /// returns the active editor's output.
    pub(super) fn central_views(
        &mut self,
        ui: &mut Ui,
        base: &ViewConfig,
        replacing_tab: Option<u64>,
    ) -> EditorOutput {
        let g_act = self.active_group();
        self.views.last_in_group[g_act as usize] = Some(self.tabs[self.active].id);
        let rect = ui.available_rect_before_wrap();
        ui.allocate_rect(rect, Sense::hover());
        let mut out = EditorOutput::default();
        let mut activate = None;
        if !self.groups_shown() {
            let mut child = ui.new_child(UiBuilder::new().max_rect(rect));
            let idx = self.active;
            out = self.tab_area(&mut child, idx, true, 0, base, replacing_tab, &mut activate);
        } else {
            let n = self.group_count();
            let arrangement = self.settings.views.arrangement;
            // Areas of the groups; `None` for a cascaded group behind the
            // active one (only its tab strip shows).
            let mut areas: Vec<Option<Rect>> = vec![None; n];
            let mut strips: Vec<Rect> = Vec::new();
            let two = n == 2
                && matches!(
                    arrangement,
                    GroupArrangement::Columns | GroupArrangement::Rows | GroupArrangement::Tile
                );
            if two {
                let vertical = arrangement != GroupArrangement::Rows;
                let ratio = self.settings.views.group_ratio.clamp(0.15, 0.85);
                let (first, second, div) = if vertical {
                    let x = rect.left() + rect.width() * ratio;
                    (
                        Rect::from_min_max(rect.min, pos2(x - DIVIDER / 2.0, rect.bottom())),
                        Rect::from_min_max(pos2(x + DIVIDER / 2.0, rect.top()), rect.max),
                        Rect::from_min_max(
                            pos2(x - DIVIDER / 2.0, rect.top()),
                            pos2(x + DIVIDER / 2.0, rect.bottom()),
                        ),
                    )
                } else {
                    let y = rect.top() + rect.height() * ratio;
                    (
                        Rect::from_min_max(rect.min, pos2(rect.right(), y - DIVIDER / 2.0)),
                        Rect::from_min_max(pos2(rect.left(), y + DIVIDER / 2.0), rect.max),
                        Rect::from_min_max(
                            pos2(rect.left(), y - DIVIDER / 2.0),
                            pos2(rect.right(), y + DIVIDER / 2.0),
                        ),
                    )
                };
                let (start, full) = if vertical {
                    (rect.left(), rect.width())
                } else {
                    (rect.top(), rect.height())
                };
                if let Some(r) = divider(
                    ui,
                    egui::Id::unique("myedit-groups-divider"),
                    div,
                    vertical,
                    start,
                    full,
                ) {
                    self.settings.views.group_ratio = r.clamp(0.15, 0.85);
                    self.settings_dirty = Some(ui.ctx().input(|i| i.time) + 1.0);
                }
                areas = vec![Some(first), Some(second)];
            } else if arrangement == GroupArrangement::Cascade {
                // The groups behind: their tab strips, one under the other
                // and shifted right; the active group fills the rest.
                let mut y = rect.top();
                let mut k = 0.0;
                for g in 0..n {
                    if g as u8 == g_act {
                        continue;
                    }
                    let left = rect.left() + k * CASCADE_STEP;
                    strips.push(Rect::from_min_max(
                        pos2(left, y),
                        pos2(rect.right(), y + STRIP_H),
                    ));
                    y += STRIP_H;
                    k += 1.0;
                }
                let left = rect.left() + k * CASCADE_STEP;
                areas[g_act as usize] = Some(Rect::from_min_max(pos2(left, y), rect.max));
            } else {
                areas = group_cells(rect, n, arrangement)
                    .into_iter()
                    .map(Some)
                    .collect();
            }
            // Cascaded strips (groups behind the active one).
            let mut k = 0;
            for g in 0..n as u8 {
                if areas[g as usize].is_some() {
                    continue;
                }
                if let Some(strip) = strips.get(k).copied() {
                    let mut child = ui.new_child(UiBuilder::new().max_rect(strip));
                    self.group_strip(&mut child, strip, g);
                    ui.painter().rect_stroke(
                        strip,
                        0.0,
                        Stroke::new(1.0, ui.visuals().widgets.noninteractive.bg_stroke.color),
                        egui::StrokeKind::Inside,
                    );
                }
                k += 1;
            }
            for g in 0..n as u8 {
                let Some(area) = areas[g as usize] else {
                    continue;
                };
                let mut child = ui.new_child(UiBuilder::new().max_rect(area));
                let strip = Rect::from_min_size(area.min, egui::vec2(area.width(), STRIP_H));
                let body = Rect::from_min_max(pos2(area.left(), strip.bottom()), area.max);
                self.group_strip(&mut child, strip, g);
                let Some(idx) = self.group_visible(g) else {
                    continue;
                };
                let active = g == g_act;
                let mut body_ui = ui.new_child(UiBuilder::new().max_rect(body));
                let o = self.tab_area(
                    &mut body_ui,
                    idx,
                    active,
                    g * 2,
                    base,
                    replacing_tab,
                    &mut activate,
                );
                if active {
                    out = o;
                } else if o.zoom.is_some() {
                    out.zoom = o.zoom;
                }
                if active {
                    ui.painter().hline(
                        area.x_range(),
                        area.top() + 1.0,
                        Stroke::new(2.0, ui.visuals().selection.stroke.color),
                    );
                }
            }
        }
        match activate {
            Some(Activate::Pane) => self.swap_panes(self.active),
            Some(Activate::Tab(i, pane)) => {
                self.active = i;
                self.on_tab_switch();
                if pane {
                    self.swap_panes(i);
                }
            }
            None => {}
        }
        out
    }

    /// The tab strip of group `g` (only when several groups are shown).
    fn group_strip(&mut self, ui: &mut Ui, rect: Rect, g: u8) {
        let mut switch = None;
        let mut close = None;
        let mut new = false;
        let shown = self.group_visible(g);
        ui.painter()
            .rect_filled(rect, 0.0, ui.visuals().faint_bg_color);
        let mut strip = ui.new_child(UiBuilder::new().max_rect(rect.shrink2(egui::vec2(4.0, 2.0))));
        egui::ScrollArea::horizontal()
            .id_salt(("group-tabs", g))
            .show(&mut strip, |ui| {
                ui.horizontal(|ui| {
                    for (i, t) in self
                        .tabs
                        .iter()
                        .enumerate()
                        .filter(|(_, t)| t.view.group == g)
                    {
                        let dirty = if t.doc.is_dirty() { "• " } else { "" };
                        let r =
                            ui.selectable_label(Some(i) == shown, format!("{dirty}{}", t.title()));
                        if r.clicked() {
                            switch = Some(i);
                        }
                        if r.middle_clicked() {
                            close = Some(i);
                        }
                        if ui
                            .add(Button::new("×").small().frame(false))
                            .on_hover_text("Cerrar")
                            .clicked()
                        {
                            close = Some(i);
                        }
                        ui.add_space(4.0);
                    }
                    if ui
                        .add(Button::new("+").small().frame(false))
                        .on_hover_text("Nuevo documento en este grupo")
                        .clicked()
                    {
                        new = true;
                    }
                });
            });
        if new {
            self.new_tab();
            if let Some(t) = self.tabs.last_mut() {
                t.view.group = g;
            }
        }
        if let Some(i) = switch {
            self.active = i;
            self.on_tab_switch();
        }
        if let Some(i) = close {
            self.request_close(i);
        }
    }

    /// One tab's area: its hex view, its split panes or its editor.
    #[allow(clippy::too_many_arguments)]
    fn tab_area(
        &mut self,
        ui: &mut Ui,
        idx: usize,
        active: bool,
        pane0: u8,
        base: &ViewConfig,
        replacing_tab: Option<u64>,
        activate: &mut Option<Activate>,
    ) -> EditorOutput {
        let font_size = base.font_size;
        // One side of a comparison (compare.rs): aligned rows, no wrap.
        let cmp = if t_split_free(&self.tabs[idx]) {
            self.compare_view(idx)
        } else {
            None
        };
        let macro_lock = self.macros.lock_reason();
        // Tab settings and word wrap of this tab's file type, if any
        // (config_ui.rs); a huge document never wraps.
        let indent = self.tab_indent(idx);
        // A side of a comparison wraps with the compare option.
        let wrap = match (
            cmp.is_some(),
            self.tab_file_type(idx).and_then(|ty| ty.wrap),
        ) {
            (true, _) => {
                self.settings.views.compare.wrap
                    && self.tabs[idx].doc.byte_len() <= super::WRAP_LIMIT
            }
            (false, Some(w)) => w && self.tabs[idx].doc.byte_len() <= super::WRAP_LIMIT,
            (false, None) => base.wrap,
        };
        let t = &mut self.tabs[idx];
        let read_only = t.lock_reason(replacing_tab == Some(t.id)).or(macro_lock);
        let matches: &[std::ops::Range<u64>] = if active { &t.matches } else { &[] };
        let rect = ui.available_rect_before_wrap();
        if let Some(h) = &mut t.view.hex {
            // Byte edits cannot be checked against the narrowed lines: a
            // narrowed tab is read-only in the hex view.
            let read_only = read_only.or_else(|| {
                t.doc
                    .editable_range()
                    .is_some()
                    .then_some(crate::editor::NARROW_LOCKED)
            });
            let cfg = |pane: u8, passive: bool, request_focus: bool| HexConfig {
                font_size,
                request_focus,
                interactive: base.interactive,
                read_only,
                pane,
                passive,
            };
            let o = match &mut t.view.split {
                None => {
                    let o = h.show(
                        ui,
                        &mut t.doc,
                        &cfg(pane0, !active, active && base.request_focus),
                    );
                    if o.activated {
                        *activate = Some(Activate::Tab(idx, false));
                    }
                    o
                }
                // Split window: two hex views of the same bytes.
                Some(split) => {
                    let (first, second, div) = split_rects(rect, split.vertical, split.ratio);
                    let (full, start) = if split.vertical {
                        (rect.width(), rect.left())
                    } else {
                        (rect.height(), rect.top())
                    };
                    if let Some(r) = divider(
                        ui,
                        egui::Id::unique("myedit-split-divider").with(idx),
                        div,
                        split.vertical,
                        start,
                        full,
                    ) {
                        split.ratio = r.clamp(0.1, 0.9);
                        self.settings.views.split_ratio = split.ratio;
                        self.settings_dirty = Some(ui.ctx().input(|i| i.time) + 1.0);
                    }
                    let (a_rect, p_rect, a_pane, p_pane) = if split.active_second {
                        (second, first, pane0 + 1, pane0)
                    } else {
                        (first, second, pane0, pane0 + 1)
                    };
                    let other = split
                        .hex_other
                        .get_or_insert_with(|| HexView::at(h.caret()));
                    let mut a_ui = ui.new_child(UiBuilder::new().max_rect(a_rect));
                    let o = h.show(
                        &mut a_ui,
                        &mut t.doc,
                        &cfg(a_pane, !active, active && base.request_focus),
                    );
                    let mut p_ui = ui.new_child(UiBuilder::new().max_rect(p_rect));
                    let po = other.show(&mut p_ui, &mut t.doc, &cfg(p_pane, true, false));
                    if po.activated || o.activated {
                        *activate = Some(if active && po.activated {
                            Activate::Pane
                        } else {
                            Activate::Tab(idx, po.activated)
                        });
                    }
                    let mut o = o;
                    o.edited |= po.edited;
                    if o.message.is_none() {
                        o.message = po.message;
                    }
                    o
                }
            };
            if o.edited {
                t.matches.clear();
                t.mark_results_stale();
            }
            return EditorOutput {
                message: o.message,
                edited: o.edited,
                ..EditorOutput::default()
            };
        }
        // CSV mode: the grid replaces the text view (csv_ui.rs).
        if t.csv.view.is_some() {
            let read_only = read_only.map(str::to_string);
            let o = self.csv_grid(
                ui,
                idx,
                (
                    font_size,
                    active && base.request_focus,
                    base.interactive,
                    pane0,
                    !active,
                ),
                read_only.as_deref(),
            );
            if let Some(o) = o {
                if o.activated {
                    *activate = Some(Activate::Tab(idx, false));
                }
                return o;
            }
            return EditorOutput::default();
        }
        // Display options of this tab's document (per-language tab
        // settings); marks of the visible text only for the active tab.
        let mut display = base.display.clone();
        (display.tab_width, display.insert_spaces) = indent;
        let marks: &[(std::ops::Range<u64>, egui::Color32)] = if active { &t.marks } else { &[] };
        // Spelling errors of the active document (filetools.rs).
        let squiggles: &[std::ops::Range<u64>] = if active { &self.ft.squiggles } else { &[] };
        let cfg = |pane: u8, passive: bool, request_focus: bool| ViewConfig {
            font_size,
            wrap,
            matches,
            squiggles,
            request_focus,
            interactive: base.interactive,
            read_only,
            marks,
            bookmarks: Some(&t.bookmarks),
            hits: t.results.as_ref().map(|r| &r.fa),
            scroll_marks: base.scroll_marks,
            minimap: base.minimap,
            display: &display,
            pane,
            passive,
            compare: cmp.as_ref(),
        };
        let Some(split) = &mut t.view.split else {
            // Git change markers and blame are drawn around the editor
            // (side_commands.rs).
            let o = super::side_commands::show_editor(
                ui,
                &mut t.ed,
                &mut t.doc,
                t.id,
                &cfg(pane0, !active, active && base.request_focus),
                &mut self.side,
            );
            if o.activated {
                *activate = Some(Activate::Tab(idx, false));
            }
            return o;
        };
        // Two panes.
        let (first, second, div) = split_rects(rect, split.vertical, split.ratio);
        let full = if split.vertical {
            rect.width()
        } else {
            rect.height()
        };
        let start = if split.vertical {
            rect.left()
        } else {
            rect.top()
        };
        if let Some(r) = divider(
            ui,
            egui::Id::unique("myedit-split-divider").with(idx),
            div,
            split.vertical,
            start,
            full,
        ) {
            split.ratio = r.clamp(0.1, 0.9);
            self.settings.views.split_ratio = split.ratio;
            self.settings_dirty = Some(ui.ctx().input(|i| i.time) + 1.0);
        }
        let (a_rect, p_rect, a_pane, p_pane) = if split.active_second {
            (second, first, pane0 + 1, pane0)
        } else {
            (first, second, pane0, pane0 + 1)
        };
        let mut a_ui = ui.new_child(UiBuilder::new().max_rect(a_rect));
        let out = t.ed.show(
            &mut a_ui,
            &mut t.doc,
            &cfg(a_pane, !active, active && base.request_focus),
        );
        // The passive pane follows the edits and, optionally, the scroll.
        split.other.follow_edits(&t.doc, split.seen);
        split.seen = t.doc.version();
        let now_scroll = t.ed.scroll_pos();
        if self.settings.views.sync_scroll && now_scroll != split.last_scroll {
            let (l0, x0) = split.last_scroll;
            let (l1, x1) = now_scroll;
            let (pl, px) = split.other.scroll_pos();
            let line = if l1 >= l0 {
                pl.saturating_add(l1 - l0)
            } else {
                pl.saturating_sub(l0 - l1)
            };
            split.other.set_scroll_pos(line, px + (x1 - x0));
        }
        split.last_scroll = now_scroll;
        let mut p_ui = ui.new_child(UiBuilder::new().max_rect(p_rect));
        let pout = split
            .other
            .show(&mut p_ui, &mut t.doc, &cfg(p_pane, true, false));
        if pout.activated || out.activated {
            *activate = Some(if active && pout.activated {
                Activate::Pane
            } else {
                Activate::Tab(idx, pout.activated)
            });
        }
        if pout.zoom.is_some() && out.zoom.is_none() {
            let mut out = out;
            out.zoom = pout.zoom;
            return out;
        }
        out
    }

    // ------------------------------------------------------------------
    // Named window layouts
    // ------------------------------------------------------------------

    /// The current arrangement as a layout named `name`.
    pub(super) fn current_layout(&self, name: &str) -> WindowLayout {
        let t = &self.tabs[self.active];
        let panels = PANEL_COMMANDS
            .iter()
            .filter_map(|id| {
                let c = self.cmds.reg.get(id)?;
                let f = c.checked?;
                Some((id.to_string(), f(self)))
            })
            .collect();
        WindowLayout {
            name: name.to_string(),
            groups: self.groups_shown(),
            group_ratio: self.settings.views.group_ratio,
            group_count: self.group_count(),
            arrangement: self.settings.views.arrangement,
            split: t.view.split.as_ref().map(|s| (s.vertical, s.ratio)),
            panels,
        }
    }

    /// Puts layout `l` back: the number and arrangement of the tab
    /// groups (tabs are moved to make the groups that are missing), the
    /// split of the active tab and the panels. Returns a message.
    pub(super) fn apply_layout(&mut self, ctx: &Context, l: &WindowLayout) -> String {
        let want = match l.group_count {
            0 if l.groups => 2,
            0 => 1,
            n => n,
        };
        if want != self.group_count() {
            if want == 1 {
                self.join_groups();
            } else if want == 2 && self.group_count() == 1 && self.tabs.len() > 1 {
                // As in 0.7.0: the active tab goes to the second group.
                self.move_to_other_group();
            } else {
                self.set_group_count(want);
            }
        }
        if want > 1 {
            self.settings.views.group_ratio = l.group_ratio.clamp(0.15, 0.85);
            self.settings.views.arrangement = l.arrangement;
        }
        match l.split {
            Some((vertical, ratio)) => {
                self.split_active(vertical);
                if let Some(s) = &mut self.tabs[self.active].view.split {
                    s.ratio = ratio.clamp(0.1, 0.9);
                }
            }
            None => self.unsplit_active(),
        }
        let mut failed = Vec::new();
        for (id, &want) in &l.panels {
            let Some(c) = self.cmds.reg.get(id) else {
                continue;
            };
            let shown = c.checked.is_some_and(|f| f(self));
            if shown != want && self.run_command(ctx, id).is_err() {
                failed.push(id.as_str());
            }
        }
        self.focus_editor = true;
        if failed.is_empty() {
            format!("Diseño «{}» aplicado", l.name)
        } else {
            format!(
                "Diseño «{}» aplicado; no se pudo cambiar: {}",
                l.name,
                failed.join(", ")
            )
        }
    }

    /// Saves the current arrangement as layout `name` (replacing one with
    /// the same name).
    pub(super) fn save_layout(&mut self, ctx: &Context, name: &str) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("Escribe un nombre para el diseño".into());
        }
        let l = self.current_layout(name);
        let list = &mut self.settings.views.layouts;
        match list.iter_mut().find(|x| x.name.eq_ignore_ascii_case(name)) {
            Some(x) => *x = l,
            None => list.push(l),
        }
        self.mark_settings(ctx.input(|i| i.time));
        Ok(())
    }

    pub(super) fn open_layouts(&mut self) {
        self.views.dialog = Some(ViewDialog::Layouts {
            name: String::new(),
            focus: true,
        });
    }

    // ------------------------------------------------------------------
    // Hex dialogs
    // ------------------------------------------------------------------

    pub(super) fn open_goto_offset(&mut self) {
        self.views.dialog = Some(ViewDialog::GotoOffset {
            input: String::new(),
            error: None,
            focus: true,
        });
    }

    pub(super) fn open_find_bytes(&mut self) {
        let last = self.tabs[self.active]
            .view
            .hex
            .as_ref()
            .map(|h| hexview::pattern_string(&h.last_pattern))
            .unwrap_or_default();
        self.views.dialog = Some(ViewDialog::FindBytes {
            input: last,
            as_text: false,
            error: None,
            focus: true,
        });
    }

    /// Searches the last byte pattern again from the caret.
    pub(super) fn find_bytes_next(&mut self) {
        let t = &mut self.tabs[self.active];
        if let Some(h) = &mut t.view.hex {
            if h.last_pattern.is_empty() {
                self.open_find_bytes();
            } else {
                let p = h.last_pattern.clone();
                h.start_find(&mut t.doc, p);
            }
        }
    }

    pub(super) fn views_dialog_open(&self) -> bool {
        self.views.dialog.is_some()
    }

    pub(super) fn views_dialogs(&mut self, ctx: &Context) {
        let Some(mut d) = self.views.dialog.take() else {
            return;
        };
        let mut keep = true;
        let enter = ctx.input(|i| i.key_pressed(egui::Key::Enter));
        let esc = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let len = self.tabs[self.active].doc.byte_len();
        match &mut d {
            ViewDialog::Layouts { name, focus } => {
                let mut apply = None;
                let mut remove = None;
                let mut save = false;
                egui::Window::new(crate::i18n::tr("Diseños de ventana"))
                    .collapsible(false)
                    .resizable(false)
                    .anchor(egui::Align2::CENTER_TOP, [0.0, 80.0])
                    .show(ctx, |ui| {
                        ui.label(
                            RichText::new(
                                "Grupos de pestañas, división de la ventana y paneles abiertos.",
                            )
                            .small()
                            .weak(),
                        );
                        if self.settings.views.layouts.is_empty() {
                            ui.label(RichText::new("No hay diseños guardados.").weak());
                        }
                        for (i, l) in self.settings.views.layouts.iter().enumerate() {
                            ui.horizontal(|ui| {
                                if ui.button(&l.name).on_hover_text("Aplicar").clicked() {
                                    apply = Some(i);
                                }
                                if ui.small_button("🗑").on_hover_text("Borrar").clicked() {
                                    remove = Some(i);
                                }
                            });
                        }
                        ui.separator();
                        ui.horizontal(|ui| {
                            let r = ui.add(
                                TextEdit::singleline(name)
                                    .hint_text("Nombre del diseño actual")
                                    .desired_width(200.0),
                            );
                            if std::mem::take(focus) {
                                r.request_focus();
                            }
                            save |= ui.button("Guardar").clicked();
                            keep &= !ui.button("Cerrar").clicked();
                        });
                    });
                if save || (enter && !name.trim().is_empty()) {
                    match self.save_layout(ctx, name) {
                        Ok(()) => {
                            self.set_message(format!("Diseño «{}» guardado", name.trim()));
                            name.clear();
                        }
                        Err(e) => self.set_message(e),
                    }
                }
                if let Some(i) = remove {
                    self.settings.views.layouts.remove(i);
                    self.mark_settings(ctx.input(|i| i.time));
                }
                if let Some(i) = apply {
                    let l = self.settings.views.layouts[i].clone();
                    let m = self.apply_layout(ctx, &l);
                    self.set_message(m);
                    keep = false;
                }
            }
            ViewDialog::GotoOffset {
                input,
                error,
                focus,
            } => {
                let mut go = false;
                egui::Window::new(crate::i18n::tr("Ir al desplazamiento"))
                    .collapsible(false)
                    .resizable(false)
                    .anchor(egui::Align2::CENTER_TOP, [0.0, 80.0])
                    .show(ctx, |ui| {
                        ui.label(format!(
                            "Desplazamiento (0 a {len}; hexadecimal con 0x o h, relativo con + o -):"
                        ));
                        let r = ui.add(TextEdit::singleline(input).desired_width(260.0));
                        if std::mem::take(focus) {
                            r.request_focus();
                        }
                        if let Some(e) = error {
                            ui.colored_label(ui.visuals().error_fg_color, e.as_str());
                        }
                        ui.horizontal(|ui| {
                            go |= ui.button("Ir").clicked();
                            keep &= !ui.button("Cancelar").clicked();
                        });
                    });
                if go || enter {
                    let t = &mut self.tabs[self.active];
                    let from = t.view.hex.as_ref().map_or(0, |h| h.caret());
                    match hexview::parse_offset(input, from) {
                        Some(off) if off <= len => {
                            if let Some(h) = &mut t.view.hex {
                                h.goto(&t.doc, off);
                            }
                            keep = false;
                            self.focus_editor = true;
                        }
                        Some(_) => *error = Some(format!("Fuera del documento (0 a {len})")),
                        None => *error = Some("No es un desplazamiento válido".into()),
                    }
                }
            }
            ViewDialog::FindBytes {
                input,
                as_text,
                error,
                focus,
            } => {
                let mut go = false;
                egui::Window::new(crate::i18n::tr("Buscar bytes"))
                    .collapsible(false)
                    .resizable(false)
                    .anchor(egui::Align2::CENTER_TOP, [0.0, 80.0])
                    .show(ctx, |ui| {
                        ui.label(if *as_text {
                            "Texto (se busca como bytes UTF-8):"
                        } else {
                            "Bytes en hexadecimal (p. ej. «DE AD BE EF», «0x4D5A» o «4D 5A ?? 00»; ?? = cualquier byte):"
                        });
                        let r = ui.add(TextEdit::singleline(input).desired_width(320.0));
                        if std::mem::take(focus) {
                            r.request_focus();
                        }
                        ui.checkbox(as_text, "Buscar texto en lugar de bytes");
                        if let Some(e) = error {
                            ui.colored_label(ui.visuals().error_fg_color, e.as_str());
                        }
                        ui.label(
                            RichText::new("Busca desde el cursor hacia delante y continúa desde el principio.")
                                .small()
                                .weak(),
                        );
                        ui.horizontal(|ui| {
                            go |= ui.button("Buscar siguiente").clicked();
                            keep &= !ui.button("Cerrar").clicked();
                        });
                    });
                if go || enter {
                    let pat = if *as_text {
                        Some(input.bytes().map(Some).collect::<Vec<_>>()).filter(|p| !p.is_empty())
                    } else {
                        hexview::parse_hex_pattern(input)
                    };
                    match pat {
                        Some(p) if p.len() <= hexview::MAX_PATTERN => {
                            let t = &mut self.tabs[self.active];
                            if let Some(h) = &mut t.view.hex {
                                h.start_find(&mut t.doc, p);
                            }
                            keep = false;
                            self.focus_editor = true;
                        }
                        Some(_) => {
                            *error = Some(format!(
                                "El patrón es demasiado largo (máximo {} bytes)",
                                hexview::MAX_PATTERN
                            ))
                        }
                        None => *error = Some("Escribe bytes completos en hexadecimal".into()),
                    }
                }
            }
        }
        if keep && !esc {
            self.views.dialog = Some(d);
        }
    }
}

/// (first, second, divider) rectangles of a split of `r`.
/// A tab shown as one plain editor (compare panes have no split).
fn t_split_free(t: &super::Tab) -> bool {
    t.view.split.is_none() && t.view.hex.is_none()
}

fn split_rects(r: Rect, vertical: bool, ratio: f32) -> (Rect, Rect, Rect) {
    if vertical {
        let x = r.left() + r.width() * ratio;
        (
            Rect::from_min_max(r.min, pos2(x - DIVIDER / 2.0, r.bottom())),
            Rect::from_min_max(pos2(x + DIVIDER / 2.0, r.top()), r.max),
            Rect::from_min_max(
                pos2(x - DIVIDER / 2.0, r.top()),
                pos2(x + DIVIDER / 2.0, r.bottom()),
            ),
        )
    } else {
        let y = r.top() + r.height() * ratio;
        (
            Rect::from_min_max(r.min, pos2(r.right(), y - DIVIDER / 2.0)),
            Rect::from_min_max(pos2(r.left(), y + DIVIDER / 2.0), r.max),
            Rect::from_min_max(
                pos2(r.left(), y - DIVIDER / 2.0),
                pos2(r.right(), y + DIVIDER / 2.0),
            ),
        )
    }
}

/// A draggable divider; returns the new ratio while dragged.
fn divider(
    ui: &mut Ui,
    id: egui::Id,
    rect: Rect,
    vertical: bool,
    start: f32,
    full: f32,
) -> Option<f32> {
    let resp = ui.interact(rect, id, Sense::drag());
    let vis = ui.visuals();
    let col = if resp.hovered() || resp.dragged() {
        vis.widgets.hovered.bg_fill
    } else {
        vis.widgets.noninteractive.bg_stroke.color
    };
    ui.painter().rect_filled(rect, 0.0, vis.panel_fill);
    let line = if vertical {
        [
            pos2(rect.center().x, rect.top()),
            pos2(rect.center().x, rect.bottom()),
        ]
    } else {
        [
            pos2(rect.left(), rect.center().y),
            pos2(rect.right(), rect.center().y),
        ]
    };
    ui.painter().line_segment(line, Stroke::new(1.0, col));
    if resp.hovered() || resp.dragged() {
        ui.ctx().set_cursor_icon(if vertical {
            CursorIcon::ResizeHorizontal
        } else {
            CursorIcon::ResizeVertical
        });
    }
    let p = resp.interact_pointer_pos().filter(|_| resp.dragged())?;
    let pos = if vertical { p.x } else { p.y };
    (full > 0.0).then(|| (pos - start) / full)
}

/// Rectangles of `n` tab groups in `rect` (columns, rows or a grid whose
/// last row is stretched over the whole width).
fn group_cells(rect: Rect, n: usize, arrangement: GroupArrangement) -> Vec<Rect> {
    let n = n.max(1);
    let (cols, rows) = match arrangement {
        GroupArrangement::Columns | GroupArrangement::Cascade => (n, 1),
        GroupArrangement::Rows => (1, n),
        GroupArrangement::Tile => {
            let cols = (n as f32).sqrt().ceil() as usize;
            (cols, n.div_ceil(cols))
        }
    };
    let gap = DIVIDER;
    let h = (rect.height() - gap * (rows - 1) as f32) / rows as f32;
    let mut out = Vec::with_capacity(n);
    for r in 0..rows {
        let in_row = if r == rows - 1 {
            n - cols * (rows - 1)
        } else {
            cols
        };
        let w = (rect.width() - gap * (in_row - 1) as f32) / in_row as f32;
        for c in 0..in_row {
            let min = pos2(
                rect.left() + c as f32 * (w + gap),
                rect.top() + r as f32 * (h + gap),
            );
            out.push(Rect::from_min_size(min, egui::vec2(w, h)));
        }
    }
    out
}

// ----------------------------------------------------------------------
// Commands (menu Ventana, Ver, Archivo, Buscar)
// ----------------------------------------------------------------------

fn need_split(a: &MyEditApp) -> Result<(), &'static str> {
    if a.has_split() {
        Ok(())
    } else {
        Err("La ventana no está dividida")
    }
}

fn can_split(_a: &MyEditApp) -> Result<(), &'static str> {
    Ok(())
}

fn need_hex(a: &MyEditApp) -> Result<(), &'static str> {
    if a.has_hex() {
        Ok(())
    } else {
        Err("Solo en la vista hexadecimal (Ver › Vista hexadecimal)")
    }
}

fn need_panes(a: &MyEditApp) -> Result<(), &'static str> {
    if a.has_split() || a.groups_shown() {
        Ok(())
    } else {
        Err("No hay otro panel: divide la ventana o mueve una pestaña a otro grupo")
    }
}

fn need_file(a: &MyEditApp) -> Result<(), &'static str> {
    let d = &a.tabs[a.active].doc;
    if d.path().is_none() {
        Err("El documento no tiene archivo")
    } else if d.is_dirty() {
        Err("Guarda o descarta los cambios antes de reabrir el archivo")
    } else {
        Ok(())
    }
}

/// Commands that show or hide a panel or bar (with a checked state),
/// recorded by the named window layouts. Ids that a build does not have
/// are skipped.
const PANEL_COMMANDS: &[&str] = &[
    "explorer.toggle",
    "git.panel",
    "ai.panel",
    "code.problems",
    "csv.problems",
    "datos.panel",
    "macro.output",
    "view.bookmarks_panel",
    "view.markers_panel",
    "view.outline_panel",
    "view.results_panel",
    "view.open_docs",
    "view.preview",
    "view.web",
    "view.minimap",
    "view.favorites_bar",
];

/// Registers the view commands.
pub(super) fn register_views(r: &mut AppRegistry) {
    let w = Menu::Ventana;
    r.add(
        Command::new(
            "window.layouts",
            "Diseños de ventana…",
            w,
            |a: &mut MyEditApp, _| a.open_layouts(),
        )
        .tooltip("Guarda y recupera con un nombre la disposición de grupos, divisiones y paneles")
        .menu(40),
    );
    r.add(
        Command::new(
            "window.split_horizontal",
            "Dividir horizontalmente",
            w,
            |a: &mut MyEditApp, _| a.split_active(false),
        )
        .keys(&["Ctrl+F12"])
        .enabled(can_split)
        .radio(|a| a.tabs[a.active].view.split.as_ref().is_some_and(|s| !s.vertical))
        .tooltip("Dos vistas del mismo documento, una encima de la otra, cada una con su cursor y su desplazamiento")
        .menu(30),
    );
    r.add(
        Command::new(
            "window.split_vertical",
            "Dividir verticalmente",
            w,
            |a: &mut MyEditApp, _| a.split_active(true),
        )
        .keys(&["Ctrl+Shift+F12"])
        .enabled(can_split)
        .radio(|a| {
            a.tabs[a.active]
                .view
                .split
                .as_ref()
                .is_some_and(|s| s.vertical)
        })
        .tooltip("Dos vistas del mismo documento, lado a lado")
        .menu(30),
    );
    r.add(
        Command::new(
            "window.unsplit",
            "Quitar la división",
            w,
            |a: &mut MyEditApp, _| a.unsplit_active(),
        )
        .keys(&["Shift+F12"])
        .enabled(need_split)
        .menu(30),
    );
    r.add(
        Command::new(
            "window.sync_scroll",
            "Desplazamiento sincronizado",
            w,
            |a: &mut MyEditApp, ctx| {
                a.settings.views.sync_scroll = !a.settings.views.sync_scroll;
                a.mark_settings(ctx.input(|i| i.time));
            },
        )
        .checked(|a| a.settings.views.sync_scroll)
        .tooltip("Al desplazar un panel de la ventana dividida, el otro se desplaza lo mismo")
        .menu(30),
    );
    r.add(
        Command::new(
            "window.next_pane",
            "Cambiar de panel",
            w,
            |a: &mut MyEditApp, _| a.next_pane(),
        )
        .keys(&["F6"])
        .enabled(need_panes)
        .menu(30),
    );
    r.add(
        Command::new(
            "window.move_to_other_group",
            "Mover la pestaña al grupo siguiente",
            w,
            |a: &mut MyEditApp, _| a.move_to_other_group(),
        )
        .enabled(|a| {
            if a.tabs.len() > 1 {
                Ok(())
            } else {
                Err("Hace falta más de una pestaña")
            }
        })
        .tooltip("Con un solo grupo, crea un segundo grupo de pestañas")
        .menu(40),
    );
    r.add(
        Command::new(
            "window.move_to_new_group",
            "Mover la pestaña a un grupo nuevo",
            w,
            |a: &mut MyEditApp, _| a.move_to_new_group(),
        )
        .enabled(|a| {
            if a.tabs.len() < 2 {
                Err("Hace falta más de una pestaña")
            } else if a.group_count() >= MAX_GROUPS {
                Err("Ya hay cuatro grupos de pestañas")
            } else {
                Ok(())
            }
        })
        .tooltip("Hasta cuatro grupos de pestañas, en columnas, filas, mosaico o cascada")
        .menu(40),
    );
    for (id, name, arr, tip) in [
        (
            "window.arrange_columns",
            "Grupos: en columnas",
            GroupArrangement::Columns,
            "Los grupos de pestañas lado a lado",
        ),
        (
            "window.arrange_rows",
            "Grupos: en filas",
            GroupArrangement::Rows,
            "Los grupos de pestañas uno encima de otro",
        ),
        (
            "window.tile",
            "Grupos: mosaico",
            GroupArrangement::Tile,
            "Los grupos de pestañas en una cuadrícula",
        ),
        (
            "window.cascade",
            "Grupos: cascada",
            GroupArrangement::Cascade,
            "El grupo activo delante; de los demás se ven sus pestañas, escalonadas",
        ),
    ] {
        let run: fn(&mut MyEditApp, &Context) = match arr {
            GroupArrangement::Columns => |a, ctx| a.set_arrangement(ctx, GroupArrangement::Columns),
            GroupArrangement::Rows => |a, ctx| a.set_arrangement(ctx, GroupArrangement::Rows),
            GroupArrangement::Tile => |a, ctx| a.set_arrangement(ctx, GroupArrangement::Tile),
            GroupArrangement::Cascade => |a, ctx| a.set_arrangement(ctx, GroupArrangement::Cascade),
        };
        let checked: fn(&MyEditApp) -> bool = match arr {
            GroupArrangement::Columns => {
                |a| a.settings.views.arrangement == GroupArrangement::Columns
            }
            GroupArrangement::Rows => |a| a.settings.views.arrangement == GroupArrangement::Rows,
            GroupArrangement::Tile => |a| a.settings.views.arrangement == GroupArrangement::Tile,
            GroupArrangement::Cascade => {
                |a| a.settings.views.arrangement == GroupArrangement::Cascade
            }
        };
        r.add(
            Command::new(id, name, w, run)
                .radio(checked)
                .tooltip(tip)
                .menu(41),
        );
    }
    r.add(
        Command::new(
            "window.join_groups",
            "Unir los grupos de pestañas",
            w,
            |a: &mut MyEditApp, _| a.join_groups(),
        )
        .enabled(|a| {
            if a.groups_shown() {
                Ok(())
            } else {
                Err("Solo hay un grupo de pestañas")
            }
        })
        .menu(40),
    );

    let v = Menu::Ver;
    r.add(
        Command::new(
            "view.hex",
            "Vista hexadecimal",
            v,
            |a: &mut MyEditApp, _| a.toggle_hex(),
        )
        .keys(&["Ctrl+Shift+X"])
        .checked(|a| a.has_hex())
        .tooltip("Desplazamiento | 16 bytes | texto; edición byte a byte (Insert: insertar o sobrescribir, Tab: columna)")
        .menu(15),
    );
    r.add(
        Command::new(
            "view.hex_for_binary",
            "Abrir los archivos binarios en vista hexadecimal",
            v,
            |a: &mut MyEditApp, ctx| {
                a.settings.views.hex_for_binary = !a.settings.views.hex_for_binary;
                a.mark_settings(ctx.input(|i| i.time));
            },
        )
        .checked(|a| a.settings.views.hex_for_binary)
        .tooltip(
            "Un archivo con bytes NUL se abre como binario (bytes tal cual) en lugar de como texto",
        )
        .menu(15),
    );
    r.add(
        Command::new(
            "hex.goto",
            "Ir al desplazamiento…",
            Menu::Buscar,
            |a: &mut MyEditApp, _| a.open_goto_offset(),
        )
        .enabled(need_hex)
        .menu(40),
    );
    r.add(
        Command::new(
            "hex.find",
            "Buscar bytes…",
            Menu::Buscar,
            |a: &mut MyEditApp, _| a.open_find_bytes(),
        )
        .enabled(need_hex)
        .menu(40),
    );
    r.add(
        Command::new(
            "hex.find_next",
            "Buscar bytes siguiente",
            Menu::Buscar,
            |a: &mut MyEditApp, _| a.find_bytes_next(),
        )
        .enabled(need_hex)
        .menu(40),
    );
    fn copy_as(a: &mut MyEditApp, ctx: &Context, column: Column) {
        let t = &a.tabs[a.active];
        if let Some(h) = &t.view.hex {
            match h.copy(ctx, &t.doc, column) {
                Ok(()) => a.set_message("Copiado"),
                Err(e) => a.set_message(e),
            }
        }
    }
    r.add(
        Command::new(
            "hex.copy_hex",
            "Copiar como hexadecimal",
            Menu::Editar,
            |a: &mut MyEditApp, ctx| copy_as(a, ctx, Column::Hex),
        )
        .enabled(need_hex)
        .menu(25),
    );
    r.add(
        Command::new(
            "hex.copy_text",
            "Copiar como texto",
            Menu::Editar,
            |a: &mut MyEditApp, ctx| copy_as(a, ctx, Column::Text),
        )
        .enabled(need_hex)
        .menu(25),
    );
    r.add(
        Command::new(
            "file.open_binary",
            "Abrir como binario…",
            Menu::Archivo,
            |a: &mut MyEditApp, _| a.open_binary_dialog(),
        )
        .menu(10),
    );
    r.add(
        Command::new(
            "file.reopen_binary",
            "Reabrir como binario",
            Menu::Archivo,
            |a: &mut MyEditApp, _| a.reopen_active(true),
        )
        .enabled(|a| {
            need_file(a)?;
            if a.tabs[a.active].doc.is_binary() {
                Err("Ya está abierto como binario")
            } else {
                Ok(())
            }
        })
        .menu(20),
    );
    r.add(
        Command::new(
            "file.reopen_text",
            "Reabrir como texto",
            Menu::Archivo,
            |a: &mut MyEditApp, _| a.reopen_active(false),
        )
        .enabled(|a| {
            need_file(a)?;
            if a.tabs[a.active].doc.is_binary() {
                Ok(())
            } else {
                Err("Ya está abierto como texto")
            }
        })
        .menu(20),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_sniffing_ignores_utf16() {
        assert!(!looks_binary(b"plain text\n"));
        assert!(looks_binary(b"MZ\x90\x00\x03\x00\x00\x00\x04\x00"));
        let utf16: Vec<u8> = "hola, esto es texto UTF-16 sin BOM para la prueba"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        assert!(!looks_binary(&utf16));
    }

    #[test]
    fn split_rects_cover_the_area() {
        let r = Rect::from_min_max(pos2(0.0, 0.0), pos2(200.0, 100.0));
        let (a, b, d) = split_rects(r, true, 0.25);
        assert_eq!(a.right(), 50.0 - DIVIDER / 2.0);
        assert_eq!(b.left(), 50.0 + DIVIDER / 2.0);
        assert_eq!(d.width(), DIVIDER);
        let (a, b, _) = split_rects(r, false, 0.5);
        assert_eq!(a.bottom(), 50.0 - DIVIDER / 2.0);
        assert_eq!(b.top(), 50.0 + DIVIDER / 2.0);
    }
}
