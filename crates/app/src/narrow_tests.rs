//! Narrowing through the whole app: the document's editable range is the
//! one choke point every edit path hits (editor panes, the split pane,
//! plug-ins, line endings, insert sequence, bookmarks, background jobs,
//! undo / redo). Child module of `app` (tests only).

use std::path::PathBuf;

use eframe::egui::Context;
use myedit_core::{Document, LineEnding};

use super::{MyEditApp, Tab};
use crate::editor::{EditorOutput, NARROW_LOCKED, REDO_OUTSIDE, UNDO_OUTSIDE};
use crate::instance::{Endpoint, Launch};
use crate::session;

struct T {
    app: MyEditApp,
    ctx: Context,
    root: PathBuf,
}

impl Drop for T {
    fn drop(&mut self) {
        self.app.tabs.clear();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// An app with one tab holding "z\ny\nx\nw\n" narrowed to "y\nx" (2..5).
fn narrowed_app(name: &str) -> T {
    let root = std::env::temp_dir().join(format!(
        "myedit-narrow-{name}-{}-{}",
        std::process::id(),
        crate::insert::uuid_v4()
    ));
    std::fs::create_dir_all(root.join("session")).unwrap();
    session::set_test_root(&root);
    let ctx = Context::default();
    let ep = Endpoint::named(&format!("ut-{}", crate::insert::uuid_v4()));
    let mut app = MyEditApp::new(&ctx, Launch::default(), ep);
    app.new_tab_with("z\ny\nx\nw\n");
    let t = &mut app.tabs[app.active];
    t.ed.select(&mut t.doc, 2..5);
    t.ed.narrow_to_selection(&mut t.doc);
    assert_eq!(t.doc.editable_range(), Some(2..5));
    T { app, ctx, root }
}

fn tab(t: &T) -> &Tab {
    &t.app.tabs[t.app.active]
}

fn text(t: &T) -> String {
    let d = &tab(t).doc;
    d.text(0..d.byte_len()).into_owned()
}

fn message(t: &T) -> String {
    t.app
        .message
        .as_ref()
        .map(|m| m.0.clone())
        .unwrap_or_default()
}

#[test]
fn undo_and_redo_outside_are_refused_with_a_message() {
    let mut t = narrowed_app("undo");
    {
        let tb = &mut t.app.tabs[t.app.active];
        tb.doc.set_editable_range(None);
        tb.doc.insert(0, "FUERA ").unwrap();
        tb.doc.break_undo_coalescing();
        tb.doc.set_editable_range(Some(8..11));
        assert_eq!(tb.doc.text(8..11), "y\nx");
        tb.doc.insert(9, "!").unwrap();
    }
    let ctx = t.ctx.clone();
    t.app.run_command(&ctx, "edit.undo").unwrap();
    assert_eq!(text(&t), "FUERA z\ny\nx\nw\n");
    t.app.run_command(&ctx, "edit.undo").unwrap();
    assert_eq!(text(&t), "FUERA z\ny\nx\nw\n", "outside: not undone");
    assert_eq!(message(&t), UNDO_OUTSIDE);
    assert!(tab(&t).doc.can_undo(), "the step stays in the history");
    // Redo of the inside step still works, in order.
    t.app.run_command(&ctx, "edit.redo").unwrap();
    assert_eq!(text(&t), "FUERA z\ny!\nx\nw\n");
    // Redo outside.
    let tb = &mut t.app.tabs[t.app.active];
    tb.doc.set_editable_range(None);
    tb.doc.undo();
    tb.doc.undo();
    assert_eq!(text(&t), "z\ny\nx\nw\n");
    let tb = &mut t.app.tabs[t.app.active];
    tb.doc.set_editable_range(Some(2..5));
    t.app.run_command(&ctx, "edit.redo").unwrap();
    assert_eq!(text(&t), "z\ny\nx\nw\n");
    assert_eq!(message(&t), REDO_OUTSIDE);
}

/// Enter at the end of the last narrowed line and a paste at the first
/// column of the first one: the region grows and the new lines are shown
/// and editable in the pane.
#[test]
fn enter_at_the_end_and_paste_at_the_start_extend_the_region() {
    let mut t = narrowed_app("edges");
    let tb = &mut t.app.tabs[t.app.active];
    let mut out = EditorOutput::default();
    tb.ed.set_caret(&mut tb.doc, 5, false);
    tb.ed.paste(&mut tb.doc, "\n", &mut out);
    assert_eq!(out.message, None);
    assert_eq!(tb.doc.text(0..tb.doc.byte_len()), "z\ny\nx\n\nw\n");
    assert_eq!(tb.doc.editable_range(), Some(2..6));
    tb.ed.lines.sync(&tb.doc);
    assert_eq!(
        tb.ed.lines.narrow,
        Some(1..4),
        "the new empty line is shown"
    );
    tb.ed.paste(&mut tb.doc, "nueva", &mut out);
    assert_eq!(tb.doc.text(0..tb.doc.byte_len()), "z\ny\nx\nnueva\nw\n");
    // Paste of two lines at column 0 of the first narrowed line.
    tb.ed.set_caret(&mut tb.doc, 2, false);
    tb.ed.paste(&mut tb.doc, "A\nB\n", &mut out);
    assert_eq!(out.message, None);
    assert_eq!(
        tb.doc.text(0..tb.doc.byte_len()),
        "z\nA\nB\ny\nx\nnueva\nw\n"
    );
    assert_eq!(tb.doc.editable_range(), Some(2..15));
    tb.ed.lines.sync(&tb.doc);
    assert_eq!(tb.ed.lines.narrow, Some(1..6));
    assert!(!tb.ed.lines.proj.is_visible(0));
    assert!(!tb.ed.lines.proj.is_visible(6));
}

/// The split pane (a fresh editor) shows and enforces the same narrowing.
#[test]
fn the_split_pane_shares_the_narrowing() {
    let mut t = narrowed_app("split");
    t.app.split_active(false);
    let tb = &mut t.app.tabs[t.app.active];
    let split = tb.view.split.as_mut().expect("split");
    split.other.lines.sync(&tb.doc);
    assert_eq!(split.other.lines.narrow, Some(1..3));
    assert!(!split.other.lines.proj.is_visible(0));
    let mut out = EditorOutput::default();
    split.other.select(&mut tb.doc, 0..1);
    split.other.paste(&mut tb.doc, "Q", &mut out);
    assert_eq!(out.message.as_deref(), Some(NARROW_LOCKED));
    split.other.set_caret(&mut tb.doc, 3, false);
    split.other.paste(&mut tb.doc, "Q", &mut out);
    assert_eq!(tb.doc.text(0..tb.doc.byte_len()), "z\nyQ\nx\nw\n");
    // Widening from the main pane widens both.
    tb.ed.widen(&mut tb.doc);
    let split = tb.view.split.as_mut().expect("split");
    split.other.lines.sync(&tb.doc);
    assert_eq!(split.other.lines.narrow, None);
}

/// A plug-in edits through the host's document: every call of an edit
/// sequence outside the region is refused by the document itself.
#[cfg(feature = "emeditor-plugins")]
#[test]
fn plugin_edit_sequences_cannot_reach_hidden_text() {
    use myedit_plugins::editor::EditorHost;
    let mut t = narrowed_app("plugin");
    let id = tab(&t).id;
    let doc = t.app.document_mut(id).unwrap();
    assert_eq!(
        doc.insert(0, "x"),
        Err(myedit_core::EditError::OutsideEditable)
    );
    assert_eq!(
        doc.delete(4..7),
        Err(myedit_core::EditError::OutsideEditable)
    );
    doc.begin_undo_group();
    assert_eq!(doc.insert(3, "+"), Ok(()));
    assert_eq!(
        doc.replace(5..8, "zz"),
        Err(myedit_core::EditError::OutsideEditable)
    );
    doc.end_undo_group();
    assert_eq!(text(&t), "z\ny+\nx\nw\n");
    // The plug-in API's own insert at a caret outside.
    let t2 = &mut t.app.tabs[t.app.active];
    t2.ed.set_caret(&mut t2.doc, 8, false);
    assert!(!myedit_plugins::ops::insert_text(
        &mut t.app, id, "X", false, false
    ));
    assert_eq!(text(&t), "z\ny+\nx\nw\n");
}

#[test]
fn line_ending_conversion_is_refused_while_narrowed() {
    let mut t = narrowed_app("eol");
    t.app.convert_eol(LineEnding::CrLf);
    assert_eq!(text(&t), "z\ny\nx\nw\n");
    assert!(message(&t).contains("zona estrechada"), "{}", message(&t));
}

#[test]
fn insert_sequence_is_refused_outside() {
    let mut t = narrowed_app("seq");
    let tb = &mut t.app.tabs[t.app.active];
    // Lines 0..=2 selected (the first one hidden).
    tb.ed.select(&mut tb.doc, 0..5);
    t.app
        .insert_sequence(&crate::insert::Sequence::default(), 1);
    assert_eq!(text(&t), "z\ny\nx\nw\n");
    assert_eq!(message(&t), NARROW_LOCKED);
    // Inside: numbered.
    let tb = &mut t.app.tabs[t.app.active];
    tb.ed.select(&mut tb.doc, 2..5);
    t.app
        .insert_sequence(&crate::insert::Sequence::default(), 1);
    assert_eq!(text(&t), "z\n1y\n2x\nw\n");
}

/// Deleting bookmarked lines takes each line with its terminator: the
/// last narrowed line's terminator is hidden, so that is refused; a
/// bookmark outside is refused too.
#[test]
fn bookmark_delete_and_cut_stay_inside() {
    let mut t = narrowed_app("bm");
    let ctx = t.ctx.clone();
    t.app.tabs[t.app.active].bookmarks.add_many(vec![2]);
    t.app.run_command(&ctx, "bookmark.delete").unwrap();
    assert_eq!(text(&t), "z\ny\nx\nw\n");
    assert_eq!(message(&t), NARROW_LOCKED);
    t.app.tabs[t.app.active].bookmarks.add_many(vec![3]);
    t.app.run_command(&ctx, "bookmark.cut").unwrap();
    assert_eq!(text(&t), "z\ny\nx\nw\n");
    assert_eq!(message(&t), NARROW_LOCKED);
    // Only the first narrowed line: its terminator is inside.
    t.app.tabs[t.app.active].bookmarks.clear();
    t.app.tabs[t.app.active].bookmarks.add_many(vec![1]);
    t.app.run_command(&ctx, "bookmark.delete").unwrap();
    assert_eq!(text(&t), "z\nx\nw\n");
}

/// A background "replace all" planned on the whole document before the
/// tab was narrowed is refused when it is applied (nothing replaced, a
/// clear message).
#[test]
fn a_background_replace_applied_after_narrowing_is_refused() {
    let mut t = narrowed_app("job");
    let ctx = t.ctx.clone();
    {
        let tb = &mut t.app.tabs[t.app.active];
        tb.doc.set_editable_range(None);
    }
    let m = myedit_core::SearchQuery::plain("\n").compile().unwrap();
    let tb = &mut t.app.tabs[t.app.active];
    let id = tb.id;
    t.app.replace_job = Some(super::ReplaceJob::spawn(
        &ctx,
        &mut tb.doc,
        id,
        m,
        " ".into(),
    ));
    // Narrowed while the job runs.
    let tb = &mut t.app.tabs[t.app.active];
    tb.doc.set_editable_range(Some(2..5));
    for _ in 0..2000 {
        t.app.poll_replace_job();
        if t.app.replace_job.is_none() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(t.app.replace_job.is_none());
    assert_eq!(text(&t), "z\ny\nx\nw\n");
    let status = t.app.find_status.clone().unwrap_or_default().0;
    assert_eq!(status, super::REPLACE_ALL_NARROWED);
}

/// A transform job computed before narrowing (here a plan touching the
/// whole document) is refused at apply time by the document.
#[test]
fn a_plan_installed_after_narrowing_is_refused_by_the_document() {
    let mut d = Document::from_text("uno\ndos\ntres\n");
    let snap = d.snapshot();
    let plan = snap
        .plan_map_lines(None, None, |l| {
            myedit_core::LineEdit::Replace(l.to_uppercase())
        })
        .unwrap();
    drop(snap);
    d.set_editable_range(Some(4..7));
    let e = myedit_core::transform::TransformError::from(d.apply_replace_plan(plan).unwrap_err());
    assert!(e.0.contains("zona estrechada"), "{e}");
    assert_eq!(d.text(0..d.byte_len()), "uno\ndos\ntres\n");
}

/// Runs "find next through every tab" for `what` and waits for the result.
fn find_in_all_tabs(t: &mut T, what: &str) {
    let ctx = t.ctx.clone();
    let m = myedit_core::SearchQuery::plain(what).compile().unwrap();
    t.app.find_in_all_tabs(&ctx, m, false);
    for _ in 0..2000 {
        t.app.lines_frame(&ctx);
        if t.app.lines.tabs_find.is_none() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("find in all tabs did not finish");
}

/// Finding is not editing: a read-only narrowed tab is searched, but only
/// inside its narrowed region; replacing in it is refused (read-only) and
/// the text is untouched.
#[test]
fn find_next_and_replace_in_a_read_only_narrowed_tab() {
    let mut t = narrowed_app("ro-find");
    let ctx = t.ctx.clone();
    t.app.tabs[t.app.active].ws.read_only = true;
    // "w" only exists outside the narrowed region.
    find_in_all_tabs(&mut t, "w");
    let status = t.app.find_status.clone().unwrap_or_default().0;
    assert_eq!(status, "No se ha encontrado en ninguna pestaña");
    // "x" is inside: found and selected.
    {
        let tb = &mut t.app.tabs[t.app.active];
        tb.ed.select(&mut tb.doc, 2..2);
    }
    find_in_all_tabs(&mut t, "x");
    assert_eq!(tab(&t).ed.selection(), 4..5);
    // Replace on the read-only tab: refused, nothing changes.
    t.app.search.query = "x".into();
    t.app.search.replacement = "Q".into();
    t.app.replace_one(&ctx);
    assert_eq!(text(&t), "z\ny\nx\nw\n");
    let status = t.app.find_status.clone().unwrap_or_default().0;
    assert_eq!(status, super::ws_app::LOCK_READ_ONLY);
}

/// Runs an agent tool that finishes at once.
fn agent(t: &mut T, name: &str, input: serde_json::Value) -> Result<String, String> {
    let ctx = t.ctx.clone();
    match t.app.agent_tool(&ctx, name, &input, false) {
        super::agent_exec::ToolExec::Done(r) => r,
        _ => panic!("{name} did not finish at once"),
    }
}

#[test]
fn agent_tools_respect_the_narrowing() {
    let mut t = narrowed_app("agent");
    // The state tells the model which lines it may touch.
    let state = agent(&mut t, "get_editor_state", serde_json::json!({})).unwrap();
    assert!(state.contains("narrowed_lines"), "{state}");
    // An edit outside the narrowed lines is refused with an explanation and
    // nothing changes; one inside is applied.
    let e = agent(
        &mut t,
        "edit_document",
        serde_json::json!({"edits": [{"start_line": 1, "new_text": "Z"}]}),
    )
    .unwrap_err();
    assert!(e.contains("cambio 1") && e.contains("estrechada"), "{e}");
    assert!(!e.contains("  "), "stray spaces in the message: {e}");
    assert_eq!(text(&t), "z\ny\nx\nw\n");
    agent(
        &mut t,
        "edit_document",
        serde_json::json!({"edits": [{"start_line": 2, "new_text": "Y"}]}),
    )
    .unwrap();
    assert_eq!(text(&t), "z\nY\nx\nw\n");
    // A selection reaching outside is clipped to the narrowed region.
    let m = agent(
        &mut t,
        "set_selection",
        serde_json::json!({"start_line": 1, "end_line": 4}),
    )
    .unwrap();
    assert!(m.contains("Recortada"), "{m}");
    let sel = tab(&t).ed.selection();
    let g = tab(&t).doc.editable_range().unwrap();
    assert!(sel.start >= g.start && sel.end <= g.end, "{sel:?} {g:?}");
}

/// A narrowed document too big for the inline conversion is refused up
/// front, like the inline one: no background job that would only fail
/// when applied (and fail again on every retry).
#[test]
fn big_line_ending_conversion_is_refused_before_planning() {
    let mut t = narrowed_app("eol-big");
    let big = "linea de relleno\n".repeat((9 << 20) / 17 + 1);
    t.app.new_tab_with(&big);
    let tb = &mut t.app.tabs[t.app.active];
    tb.ed.select(&mut tb.doc, 0..5);
    tb.ed.narrow_to_selection(&mut tb.doc);
    assert!(tb.doc.editable_range().is_some());
    let len = tb.doc.byte_len();
    assert!(len > 8 << 20);
    t.app.convert_eol(LineEnding::CrLf);
    assert!(t.app.ws.eol_job.is_none(), "background job started");
    assert!(message(&t).contains("zona estrechada"), "{}", message(&t));
    assert_eq!(tab(&t).doc.byte_len(), len);
}

/// Named window layouts (views.rs): tab groups, split and panels are
/// recorded and put back. (Uses the app harness above; nothing narrowed
/// matters here.)
#[test]
fn window_layouts_round_trip() {
    let mut t = narrowed_app("layouts");
    let ctx = t.ctx.clone();
    t.app.new_tab_with("otro\n");
    t.app.move_to_other_group();
    t.app.split_active(true);
    t.app.run_command(&ctx, "view.bookmarks_panel").unwrap();
    t.app.save_layout(&ctx, "Dos grupos").unwrap();
    let l = t.app.settings.views.layouts[0].clone();
    assert!(l.groups && l.split.is_some_and(|s| s.0), "{l:?}");
    assert_eq!(l.panels.get("view.bookmarks_panel"), Some(&true));
    // Saving again under the same name replaces it.
    t.app.save_layout(&ctx, "dos GRUPOS").unwrap();
    assert_eq!(t.app.settings.views.layouts.len(), 1);
    assert!(t.app.save_layout(&ctx, "  ").is_err());
    // Change everything, then apply the layout.
    t.app.join_groups();
    t.app.unsplit_active();
    t.app.run_command(&ctx, "view.bookmarks_panel").unwrap();
    assert!(!t.app.groups_shown());
    let m = t.app.apply_layout(&ctx, &l);
    assert!(m.contains("aplicado") && !m.contains("no se pudo"), "{m}");
    assert!(t.app.groups_shown());
    let s = t.app.tabs[t.app.active].view.split.as_ref();
    assert!(s.is_some_and(|s| s.vertical));
    assert!(t.app.lines.bookmarks_open);
}

/// More than two tab groups (0.8.0): new groups, renumbering when one is
/// emptied, F6 cycling, arrangements and layouts with four groups.
#[test]
fn up_to_four_tab_groups() {
    use crate::settings::GroupArrangement;
    let mut t = narrowed_app("groups");
    let ctx = t.ctx.clone();
    for i in 0..4 {
        t.app.new_tab_with(&format!("tab {i}\n"));
    }
    assert_eq!(t.app.group_count(), 1);
    t.app.run_command(&ctx, "window.move_to_new_group").unwrap();
    assert_eq!(t.app.group_count(), 2);
    t.app.active = 0;
    t.app.run_command(&ctx, "window.move_to_new_group").unwrap();
    t.app.active = 1;
    t.app.run_command(&ctx, "window.move_to_new_group").unwrap();
    assert_eq!(t.app.group_count(), 4);
    assert!(t.app.run_command(&ctx, "window.move_to_new_group").is_err());
    // F6 goes through the groups in order and back to the first.
    let start = t.app.active_group();
    let mut seen = vec![start];
    for _ in 0..4 {
        t.app.next_pane();
        seen.push(t.app.active_group());
    }
    assert_eq!(seen.len(), 5);
    assert_eq!(seen[4], start, "{seen:?}");
    let mut uniq = seen[..4].to_vec();
    uniq.sort();
    uniq.dedup();
    assert_eq!(uniq.len(), 4, "{seen:?}");
    // Arrangements are settings (radio entries).
    for (id, a) in [
        ("window.tile", GroupArrangement::Tile),
        ("window.cascade", GroupArrangement::Cascade),
        ("window.arrange_rows", GroupArrangement::Rows),
        ("window.arrange_columns", GroupArrangement::Columns),
    ] {
        t.app.run_command(&ctx, id).unwrap();
        assert_eq!(t.app.settings.views.arrangement, a);
    }
    // A layout with four groups in a grid.
    t.app.run_command(&ctx, "window.tile").unwrap();
    t.app.save_layout(&ctx, "Cuatro").unwrap();
    let l = t.app.settings.views.layouts[0].clone();
    assert_eq!((l.group_count, l.arrangement), (4, GroupArrangement::Tile));
    t.app.join_groups();
    t.app.run_command(&ctx, "window.arrange_columns").unwrap();
    assert_eq!(t.app.group_count(), 1);
    t.app.apply_layout(&ctx, &l);
    assert_eq!(t.app.group_count(), 4);
    assert_eq!(t.app.settings.views.arrangement, GroupArrangement::Tile);
    // Closing the only tab of a group renumbers the groups after it.
    let lone = (0..t.app.tabs.len())
        .find(|&i| {
            let g = t.app.tabs[i].view.group;
            g < 3 && t.app.tabs.iter().filter(|x| x.view.group == g).count() == 1
        })
        .expect("a group with one tab");
    t.app.close_tab(lone);
    assert_eq!(t.app.group_count(), 3);
    let mut groups: Vec<u8> = t.app.tabs.iter().map(|x| x.view.group).collect();
    groups.sort();
    groups.dedup();
    assert_eq!(groups, [0, 1, 2]);
    // A layout of 0.7.0 (no count) means two groups.
    let old: crate::settings::WindowLayout =
        serde_json::from_str(r#"{"name": "v7", "groups": true, "group_ratio": 0.4}"#).unwrap();
    t.app.apply_layout(&ctx, &old);
    assert_eq!(t.app.group_count(), 2);
    t.app.join_groups();
    assert!(!t.app.groups_shown());
}

/// "Buscar todos" of the character check switches to the checked tab
/// through `on_tab_switch` (0.7.0 review), then lists its warnings.
#[test]
fn character_check_find_all_switches_tabs_properly() {
    let mut t = narrowed_app("charcheck");
    t.app.new_tab_with("a\u{200B}b\n");
    let checked = t.app.tabs[t.app.active].id;
    t.app.new_tab_with("otro\n");
    let before = t.app.nav.tab_switches;
    t.app.nav.check = Some(super::nav_commands::CheckState::Done {
        tab: checked,
        name: "x".into(),
        report: Default::default(),
    });
    t.app.charcheck_find_all();
    assert_eq!(t.app.tabs[t.app.active].id, checked);
    assert_eq!(t.app.nav.tab_switches, before + 1);
    // Already on the checked tab: no switch.
    t.app.charcheck_find_all();
    assert_eq!(t.app.nav.tab_switches, before + 1);
}

/// Compare (0.8.0): "Comparar en hexadecimal" compares two read-only
/// dumps; "Ignorar la codificación" off reports equal texts in different
/// encodings; the wrap and encoding options are settings.
#[test]
fn compare_hex_and_encoding_option() {
    use super::CompareTarget;
    let mut t = narrowed_app("cmphex");
    let ctx = t.ctx.clone();
    t.app.new_tab_with("abc\n");
    let a = t.app.tabs[t.app.active].id;
    t.app.new_tab_with("abd\n");
    let b = t.app.tabs[t.app.active].id;
    t.app.start_compare(a, CompareTarget::Tab(b)).unwrap();
    t.app.compare_hex();
    let ids = t.app.compare.session.as_ref().unwrap().ids;
    assert!(ids != [a, b], "a new comparison of the dumps");
    let dump = |t: &T, id: u64| {
        let i = t.app.tab_index(id).unwrap();
        let d = &t.app.tabs[i].doc;
        (t.app.tabs[i].title(), d.text(0..d.byte_len()).into_owned())
    };
    let (lt, ld) = dump(&t, ids[0]);
    let (rt, rd) = dump(&t, ids[1]);
    assert!(
        lt.ends_with("(hex)") && rt.ends_with("(hex)"),
        "{lt} / {rt}"
    );
    assert!(ld.starts_with("00000000  61 62 63 0A"), "{ld}");
    assert!(rd.starts_with("00000000  61 62 64 0A"), "{rd}");
    for id in ids {
        let i = t.app.tab_index(id).unwrap();
        assert!(t.app.tabs[i].ws.read_only);
    }
    // Same text, different encodings.
    t.app.new_tab_with("same\n");
    let c = t.app.tabs[t.app.active].id;
    t.app.new_tab_with("same\n");
    let i = t.app.active;
    t.app.tabs[i]
        .doc
        .set_encoding(myedit_core::Encoding::Windows1252, false);
    let d = t.app.tabs[i].id;
    t.app.start_compare(c, CompareTarget::Tab(d)).unwrap();
    let diff = |t: &T| {
        let s = t.app.compare.session.as_ref().unwrap();
        t.app.compare_encoding_difference(s)
    };
    assert_eq!(diff(&t), None, "ignored by default");
    t.app.run_command(&ctx, "compare.ignore_encoding").unwrap();
    assert!(!t.app.settings.views.compare.ignore_encoding);
    assert_eq!(diff(&t).as_deref(), Some("UTF-8 / Windows-1252"));
    assert!(!t.app.settings.views.compare.wrap);
    t.app.run_command(&ctx, "compare.wrap").unwrap();
    assert!(t.app.settings.views.compare.wrap);
}

/// "Instalar las macros de ejemplo" (0.8.0): the four samples go to the
/// user's macro folder once; files already there are kept.
#[test]
fn sample_macros_install_once() {
    let mut t = narrowed_app("samples");
    let dir = t.root.join("macros-user");
    t.app.macros.config.folder = Some(dir.clone());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Sum.jsee"), "// mía\n").unwrap();
    assert_eq!(t.app.install_sample_macros(), 3);
    for f in ["WrapTags.jsee", "IPTip.jsee", "ValidateXml.jsee"] {
        let s = std::fs::read_to_string(dir.join(f)).unwrap();
        assert!(s.starts_with("#title"), "{f}");
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("Sum.jsee")).unwrap(),
        "// mía\n"
    );
    assert_eq!(t.app.install_sample_macros(), 0);
}

/// "Coincidencias solapadas" (0.8.0): find next starts one character after
/// the selected match, so "aa" is found twice in "aaa".
#[test]
fn overlapping_find_next() {
    let mut t = narrowed_app("overlap");
    let ctx = t.ctx.clone();
    t.app.new_tab_with("aaa\n");
    t.app.search.query = "aa".into();
    let mut found = Vec::new();
    for overlapping in [true, false] {
        t.app.search.overlapping = overlapping;
        let i = t.app.active;
        let tb = &mut t.app.tabs[i];
        tb.ed.select(&mut tb.doc, 0..2);
        let m = t.app.search.matcher().unwrap();
        t.app.find_with(&ctx, m, false);
        let start = std::time::Instant::now();
        while t.app.find_job.is_some() && start.elapsed().as_secs() < 10 {
            t.app.poll_find_job();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        found.push(t.app.tabs[i].ed.selection());
    }
    // Overlapping: 1..3; otherwise it wraps around to the first one.
    assert_eq!(found, [1..3, 0..2]);
}
