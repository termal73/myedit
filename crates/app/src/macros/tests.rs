//! Tests of the macro engine and object model against a headless host
//! (real [`Document`]s and [`Editor`]s, no window), the sample macros in
//! `samples/`, record → replay equality and stopping runaway macros.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui::{self, Event, Key, Modifiers, RawInput};
use myedit_core::{Document, Encoding};
use serde_json::{json, Value};

use super::engine::{RunOptions, Script};
use super::model::{Ask, FilesSearch, Host};
use super::recorder::Recorder;
use super::{Outcome, Runner};
use crate::editor::{Editor, EditorOutput, ViewConfig};

#[derive(Default)]
pub struct TestHost {
    pub tabs: Vec<(u64, Document, Editor)>,
    pub active: usize,
    next: u64,
    pub out: String,
    pub status: String,
    pub clip: Option<String>,
    pub commands: Vec<String>,
    pub files: Vec<FilesSearch>,
    /// Answers to alert / confirm / prompt, in order.
    pub answers: VecDeque<Value>,
    pub asked: Vec<Ask>,
    pub visible: bool,
}

impl TestHost {
    pub fn with(text: &str) -> TestHost {
        let mut h = TestHost::default();
        h.add(Document::from_text(text));
        h
    }

    fn add(&mut self, doc: Document) -> u64 {
        self.next += 1;
        self.tabs.push((self.next, doc, Editor::default()));
        self.active = self.tabs.len() - 1;
        self.next
    }

    pub fn text(&self) -> String {
        let d = &self.tabs[self.active].1;
        d.text(0..d.byte_len()).into_owned()
    }

    fn idx(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.0 == id)
    }
}

impl Host for TestHost {
    fn doc_ids(&self) -> Vec<u64> {
        self.tabs.iter().map(|t| t.0).collect()
    }
    fn active_id(&self) -> u64 {
        self.tabs[self.active].0
    }
    fn activate(&mut self, id: u64) -> bool {
        match self.idx(id) {
            Some(i) => {
                self.active = i;
                true
            }
            None => false,
        }
    }
    fn tab(&mut self, id: u64) -> Option<(&mut Document, &mut Editor)> {
        let i = self.idx(id)?;
        let t = &mut self.tabs[i];
        Some((&mut t.1, &mut t.2))
    }
    fn tab_ref(&self, id: u64) -> Option<(&Document, &Editor)> {
        let i = self.idx(id)?;
        let t = &self.tabs[i];
        Some((&t.1, &t.2))
    }
    fn new_file(&mut self) -> u64 {
        self.add(Document::new())
    }
    fn open_file(&mut self, path: &Path, _enc: Option<Encoding>) -> Result<u64, String> {
        let doc = Document::open(path).map_err(|e| e.to_string())?;
        Ok(self.add(doc))
    }
    fn close(&mut self, id: u64) -> Result<(), String> {
        let i = self.idx(id).ok_or("cerrado")?;
        self.tabs.remove(i);
        if self.tabs.is_empty() {
            self.add(Document::new());
        }
        self.active = self.active.min(self.tabs.len() - 1);
        Ok(())
    }
    /// A few registry commands, enough for the tests.
    fn run_command(&mut self, id: &str) -> Result<(), String> {
        self.commands.push(id.to_string());
        let t = &mut self.tabs[self.active];
        let (doc, ed) = (&mut t.1, &mut t.2);
        let mut out = EditorOutput::default();
        match id {
            "convert.upper" => {
                let r = ed.selection();
                let up = doc.text(r.clone()).to_uppercase();
                doc.replace(r.clone(), &up).map_err(|e| format!("{e:?}"))?;
                ed.select(doc, r.start..r.start + up.len() as u64);
            }
            "edit.duplicate_line" => {
                let l = doc.line_of_offset(ed.caret()).unwrap();
                let r = doc.line_range(l).unwrap();
                let t = format!("{}{}", doc.newline(), doc.text(r.clone()));
                doc.insert(r.end, &t).map_err(|e| format!("{e:?}"))?;
            }
            "edit.undo" => ed.undo(doc, &mut out),
            "edit.select_all" => {
                let len = doc.byte_len();
                ed.select(doc, 0..len);
            }
            _ => return Err(format!("comando desconocido «{id}»")),
        }
        Ok(())
    }
    fn command_status(&self, id: &str) -> Option<(bool, bool)> {
        match id {
            "edit.undo" => Some((self.tabs[self.active].1.can_undo(), false)),
            "convert.upper" | "edit.duplicate_line" | "edit.select_all" => Some((true, false)),
            _ => None,
        }
    }
    fn output(&mut self, text: &str) {
        self.out += text;
    }
    fn output_clear(&mut self) {
        self.out.clear();
    }
    fn output_visible(&self) -> bool {
        self.visible
    }
    fn set_output_visible(&mut self, v: bool) {
        self.visible = v;
    }
    fn status(&self) -> String {
        self.status.clone()
    }
    fn set_status(&mut self, s: &str) {
        self.status = s.to_string();
    }
    fn clipboard_get(&mut self) -> Option<String> {
        self.clip.clone()
    }
    fn clipboard_set(&mut self, s: &str) {
        self.clip = Some(s.to_string());
    }
    fn find_in_files(&mut self, req: FilesSearch) -> Result<(), String> {
        self.files.push(req);
        Ok(())
    }
}

/// Runs `src` to the end against `host`, answering questions from
/// `host.answers` (default: OK / empty).
pub fn run_with(host: &mut TestHost, src: &str, opts: RunOptions) -> Outcome {
    let mut r = Runner::start(Script::from_text("prueba.jsee", src), opts, true);
    let t0 = Instant::now();
    loop {
        if let Some(o) = r.pump(host, Duration::from_millis(20)) {
            return o;
        }
        if let Some(q) = r.question().cloned() {
            let a = host.answers.pop_front().unwrap_or(match q {
                Ask::Alert(_) => Value::Null,
                Ask::Confirm(..) => json!(true),
                Ask::Prompt(..) => json!(""),
            });
            host.asked.push(q);
            r.answer(a);
        }
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "la macro no termina"
        );
    }
}

pub fn run(host: &mut TestHost, src: &str) -> Outcome {
    run_with(host, src, RunOptions::default())
}

fn ok(host: &mut TestHost, src: &str) {
    let o = run(host, src);
    assert_eq!(o, Outcome::Done, "salida: {}", host.out);
}

fn error_of(o: Outcome) -> super::engine::MacroError {
    match o {
        Outcome::Error(e) => e,
        o => panic!("se esperaba un error: {o:?}"),
    }
}

// ----------------------------------------------------------------------
// Object model
// ----------------------------------------------------------------------

#[test]
fn text_lines_and_points() {
    let mut h = TestHost::with("uno\r\n\tdos\r\ntrés");
    ok(
        &mut h,
        r#"
        var d = document;
        OutputBar.writeln(d.GetLines() + "|" + d.Lines + "|" + d.GetLine(2) + "|" + JSON.stringify(d.GetLine(1, eeGetLineWithNewLines)));
        d.selection.SetActivePoint(eePosLogical, 3, 3);
        OutputBar.writeln(d.selection.GetActivePointX(eePosLogical) + "," + d.selection.GetActivePointY(eePosLogical));
        d.selection.SetActivePoint(eePosView, 5, 2);
        OutputBar.writeln(d.selection.GetActivePointX(eePosLogical) + "," + d.selection.GetActivePointX(eePosView));
        d.selection.SetAnchorPoint(eePosLogical, 1, 1);
        OutputBar.writeln(JSON.stringify(d.selection.Text) + "|" + d.selection.GetTopPointY(eePosLogical) + "|" + d.selection.GetBottomPointX(eePosLogical));
        d.selection.EndOfDocument(false);
        d.selection.Text = "!";
        OutputBar.writeln(d.GetLine(3) + "|" + d.selection.GetActivePos() + "|" + d.Text.length);
        "#,
    );
    assert_eq!(
        h.out,
        "3|3|\tdos|\"uno\\r\\n\"\n3,3\n2,5\n\"uno\\r\\n\\t\"|1|2\ntrés!|16|16\n"
    );
}

#[test]
fn caret_moves_follow_the_editor_rules() {
    let mut h = TestHost::with("  hola mundo\nab\nlínea larga\n");
    ok(
        &mut h,
        r#"
        var s = document.selection;
        function p() { return s.GetActivePointX(eePosLogical) + ":" + s.GetActivePointY(eePosLogical); }
        var r = [];
        s.EndOfLine(false, eeLineLogical); r.push(p());
        s.StartOfLine(false, eeLineHomeText); r.push(p());
        s.StartOfLine(false, eeLineHomeText); r.push(p());
        s.WordRight(false, 2); r.push(p());
        s.LineDown(false, 1); r.push(p());
        s.LineDown(false, 1); r.push(p());
        s.LineUp(false, 2); r.push(p());
        s.CharRight(true, 3); r.push(JSON.stringify(s.Text));
        s.CharLeft(false, 1); r.push(p());
        s.StartOfDocument(true); r.push(s.GetAnchorPointX(eePosLogical) + ":" + s.GetAnchorPointY(eePosLogical) + "/" + p());
        s.SelectLine(); r.push(JSON.stringify(s.Text));
        s.EndOfDocument(false); s.CharLeft(false, 1); s.SelectWord(); r.push(JSON.stringify(s.Text));
        OutputBar.writeln(r.join(" "));
        "#,
    );
    // Smart Home goes to the first non-blank, then to column 1; Ctrl+Right
    // stops at word ends (like the editor); vertical moves keep the column
    // across the short line "ab".
    assert_eq!(
        h.out,
        "13:1 3:1 1:1 13:1 3:2 12:3 13:1 \"\\nab\" 13:1 13:1/1:1 \"  hola mundo\\n\" \"larga\"\n"
    );
}

#[test]
fn edits_are_one_undo_step() {
    let mut h = TestHost::with("a\nb\nc\n");
    ok(
        &mut h,
        r#"
        for (var y = 1; y <= 3; y++) {
            document.selection.SetActivePoint(eePosLogical, 1, y);
            document.selection.Text = "[" + y + "]";
        }
        document.selection.NewLine();
        document.selection.DeleteLeft(1);
        "#,
    );
    assert_eq!(h.text(), "[1]a\n[2]b\n[3]c\n");
    let t = &mut h.tabs[0];
    assert!(t.1.can_undo());
    t.2.undo(&mut t.1, &mut EditorOutput::default());
    assert_eq!(h.text(), "a\nb\nc\n", "un solo paso de deshacer");
}

#[test]
fn undo_groups_and_document_undo() {
    let mut h = TestHost::with("x");
    ok(
        &mut h,
        r#"
        document.selection.EndOfDocument(false);
        document.selection.Text = "1";
        document.selection.Text = "2";
        document.Undo();
        OutputBar.writeln(document.Text);
        document.Redo();
        OutputBar.writeln(document.Text + " " + document.Saved);
        "#,
    );
    assert_eq!(h.out, "x\nx12 false\n");
}

#[test]
fn new_line_keeps_indentation() {
    let mut h = TestHost::with("    fn x() {\n}");
    ok(
        &mut h,
        "document.selection.EndOfLine(false); document.selection.NewLine(); document.selection.Text = 'y';",
    );
    assert_eq!(h.text(), "    fn x() {\n    y\n}");
}

#[test]
fn find_and_replace_flags() {
    let mut h = TestHost::with("Foo foo FOO food\nfoo");
    ok(
        &mut h,
        r#"
        var s = document.selection, r = [];
        r.push(s.Find("foo", eeFindNext | eeFindReplaceCase));
        r.push(s.GetActivePointX(eePosLogical));
        r.push(s.Find("foo", eeFindNext | eeFindReplaceCase | eeFindReplaceOnlyWord));
        r.push(s.GetActivePointY(eePosLogical));
        r.push(s.Find("foo", eeFindNext | eeFindReplaceCase | eeFindReplaceOnlyWord));
        r.push(s.Find("foo", eeFindNext | eeFindReplaceCase | eeFindReplaceOnlyWord | eeFindAround));
        r.push(s.GetActivePointX(eePosLogical));
        r.push(s.Find("foo", eeFindPrevious));
        r.push(s.Find("foo", eeFindCount));
        r.push(s.Find("f(o+)", eeFindReplaceRegExp | eeFindSelectAll));
        r.push(s.Count);
        s.StartOfDocument(false);
        r.push(s.Replace("FOO", "bar", eeFindNext | eeFindReplaceCase));
        r.push(s.Replace("fo(o)\\b", "[\\1]", eeFindReplaceRegExp | eeReplaceAll));
        r.push(s.Find("a\\nb", eeFindNext | eeFindReplaceEscSeq));
        OutputBar.writeln(r.join(","));
        try { s.Find("(", eeFindReplaceRegExp | eeFindNext); } catch (e) { OutputBar.writeln("E"); }
        "#,
    );
    assert_eq!(h.out, "1,8,1,2,0,1,8,1,5,5,5,1,3,0\nE\n");
    assert_eq!(h.text(), "[o] [o] bar food\n[o]");
}

#[test]
fn replace_in_selection_only() {
    let mut h = TestHost::with("a.b.c\na.b.c");
    ok(
        &mut h,
        r#"document.selection.SelectLine();
           OutputBar.writeln(document.selection.Replace(".", "-", eeReplaceAll | eeReplaceSelOnly));"#,
    );
    assert_eq!(h.text(), "a-b-c\na.b.c");
    assert_eq!(h.out, "2\n");
}

#[test]
fn clipboard_output_status_and_dialogs() {
    let mut h = TestHost::with("hola mundo");
    h.answers.push_back(Value::Null);
    h.answers.push_back(json!(false));
    h.answers.push_back(json!("respuesta"));
    ok(
        &mut h,
        r#"
        document.selection.WordRight(true, 1);
        document.selection.Copy();
        clipboardData.setData("Text", clipboardData.getData("Text") + "!");
        document.selection.EndOfLine(false);
        document.selection.Paste();
        alert("hola");
        var c = confirm("¿seguir?");
        var p = prompt("nombre", "def");
        status = "listo";
        OutputBar.Clear();
        OutputBar.Visible = true;
        OutputBar.Write(c + " " + p + " " + status + " " + OutputBar.Visible);
        OutputBar.WRITELN("!");
        "#,
    );
    assert_eq!(h.text(), "hola mundohola!");
    assert_eq!(h.out, "false respuesta listo true!\n");
    assert_eq!(
        h.asked,
        vec![
            Ask::Alert("hola".into()),
            Ask::Confirm("¿seguir?".into(), String::new()),
            Ask::Prompt("nombre".into(), "def".into())
        ]
    );
}

#[test]
fn documents_new_file_and_activation() {
    let mut h = TestHost::with("primero");
    ok(
        &mut h,
        r#"
        var first = document;
        var d = editor.NewFile();
        OutputBar.writeln(editor.Documents.Count + " " + (document === d) + " " + d.Index);
        document.write("segundo");
        first.Activate();
        OutputBar.writeln(document.Text + " " + editor.Documents.Item(2).Text + " " + d.Saved);
        try { d.Close(); } catch (e) { OutputBar.writeln("no cierra"); }
        d.Saved = true;
        d.Close();
        OutputBar.writeln(editor.Documents.Count + " " + (editor.ActiveDocument === first));
        var n = 0;
        for (var doc of editor.Documents) n++;
        OutputBar.writeln(n + " " + document.FullName.length + " " + document.ConfigName);
        "#,
    );
    assert_eq!(
        h.out,
        "2 true 2\nprimero segundo false\nno cierra\n1 true\n1 0 Text\n"
    );
}

#[test]
fn execute_command_by_id() {
    let mut h = TestHost::with("abc\ndef");
    ok(
        &mut h,
        r#"
        document.selection.SelectAll();
        editor.ExecuteCommandByID(4149);
        editor.ExecuteCommandByID(4409);           // EEID_ACTIVE_PANE: nada
        editor.ExecuteCommandByID(4157);           // EEID_LEFT
        OutputBar.writeln(document.selection.GetActivePointX(eePosLogical) + " " + editor.QueryStatusByID(4124));
        try { editor.ExecuteCommandByID(5000); } catch (e) { OutputBar.writeln(e.message); }
        try { editor.ExecuteCommandByID("no.existe"); } catch (e) { OutputBar.writeln(e.message); }
        "#,
    );
    assert_eq!(h.text(), "ABC\nDEF");
    assert_eq!(h.commands, ["convert.upper", "no.existe"]);
    let lines: Vec<&str> = h.out.lines().collect();
    assert_eq!(lines[0], "1 1");
    assert!(
        lines[1].contains("5000") && lines[1].contains("no tiene equivalente"),
        "{}",
        lines[1]
    );
    assert!(lines[2].contains("comando desconocido"), "{}", lines[2]);
}

#[test]
fn find_in_files_maps_flags_and_pattern() {
    let mut h = TestHost::with("");
    ok(
        &mut h,
        r#"editor.FindInFiles("aguja", "C:\\datos\\*.log", eeFindReplaceCase | eeFindReplaceRegExp | eeFindReplaceRecursive);
           editor.ReplaceInFiles("a", "b", "C:\\otros", 0);"#,
    );
    assert_eq!(h.files.len(), 2);
    let f = &h.files[0];
    assert_eq!(f.query, "aguja");
    assert_eq!(f.include, "*.log");
    assert!(f.match_case && f.regex && f.recursive && !f.whole_word);
    assert_eq!(f.folder, PathBuf::from("C:\\datos"));
    assert_eq!(h.files[1].replacement.as_deref(), Some("b"));
}

#[test]
fn errors_report_the_line() {
    let mut h = TestHost::with("x");
    let e = error_of(run(&mut h, "var a = 1;\n\nnoExiste();\n"));
    assert_eq!(e.line, Some(3), "{e}");
    assert!(e.message.contains("noExiste"), "{e}");
    let e = error_of(run(&mut h, "var a = 1;\nvar b = ;\n"));
    assert_eq!(e.line, Some(2), "{e}");
    assert!(e.message.starts_with("SyntaxError"), "{e}");
    let e = error_of(run(&mut h, "\n\ndocument.selection.Foo();"));
    assert!(
        e.message.contains("selection.Foo no está disponible"),
        "{e}"
    );
    assert_eq!(e.line, Some(3));
    let e = error_of(run(&mut h, "throw 'texto';"));
    assert_eq!(e.message, "texto");
    let e = error_of(run(&mut h, "new ActiveXObject('MyEdit.No.Existe');"));
    assert!(e.message.contains("COM"), "{e}");
    let e = error_of(run(
        &mut h,
        "editor.ExecutePlugin('Projects.dll', eePluginUserMessage, 3);",
    ));
    assert!(e.message.contains("plug-ins"), "{e}");
}

#[test]
fn quit_ends_the_macro_at_once() {
    let mut h = TestHost::with("x");
    let o = run(
        &mut h,
        "OutputBar.writeln('a'); Quit(); OutputBar.writeln('b');",
    );
    assert_eq!(o, Outcome::Quit);
    assert_eq!(h.out, "a\n");
    let o = run(
        &mut h,
        "try { Quit(); } catch (e) {} for (var i = 0; i < 1e9; i++) {}",
    );
    assert_eq!(o, Outcome::Quit, "Quit no se puede capturar");
}

#[test]
fn runaway_macros_time_out() {
    let mut h = TestHost::with("x");
    let t0 = Instant::now();
    let o = run_with(
        &mut h,
        "while (true) { try { for(;;){} } catch (e) {} }",
        RunOptions {
            timeout: Some(Duration::from_millis(300)),
            ..Default::default()
        },
    );
    assert_eq!(o, Outcome::TimedOut);
    assert!(t0.elapsed() < Duration::from_secs(5));
    let o = run_with(
        &mut h,
        "Sleep(10000);",
        RunOptions {
            timeout: Some(Duration::from_millis(200)),
            ..Default::default()
        },
    );
    assert_eq!(
        o,
        Outcome::TimedOut,
        "sleep también respeta el tiempo máximo"
    );
}

#[test]
fn the_stop_button_stops_loops_sleeps_and_dialogs() {
    for src in [
        "for (;;) {}",
        "sleep(60000);",
        "while (true) document.selection.Text = 'x';",
        "alert('esperando');",
    ] {
        let mut h = TestHost::with("");
        let mut r = Runner::start(
            Script::from_text("s.jsee", src),
            RunOptions::default(),
            true,
        );
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_millis(300) {
            assert!(r.pump(&mut h, Duration::from_millis(10)).is_none(), "{src}");
        }
        r.stop();
        let o = loop {
            if let Some(o) = r.pump(&mut h, Duration::from_millis(10)) {
                break o;
            }
            assert!(
                t0.elapsed() < Duration::from_secs(10),
                "{src} no se detiene"
            );
        };
        assert_eq!(o, Outcome::Stopped, "{src}");
    }
}

#[test]
fn arguments_and_globals() {
    let mut h = TestHost::with("");
    let o = run_with(
        &mut h,
        "OutputBar.writeln(MacroArguments.join('|') + ' ' + (Window === this) + ' ' + editor.LangID + ' ' + typeof editor.Version + ' ' + Redraw);",
        RunOptions {
            args: vec!["a".into(), "b c".into()],
            ..Default::default()
        },
    );
    assert_eq!(o, Outcome::Done);
    assert_eq!(h.out, "a|b c true 3082 string true\n");
}

#[test]
fn big_text_is_only_read_on_demand() {
    // A 70 MB document: moving and editing never copies it; reading
    // document.Text warns in the output panel.
    let line = "0123456789".repeat(10) + "\n";
    let big = line.repeat(700_000);
    let mut h = TestHost::with(&big);
    let t0 = Instant::now();
    ok(
        &mut h,
        "document.selection.EndOfDocument(false); document.selection.Text = 'fin'; OutputBar.writeln(document.GetLines());",
    );
    assert!(t0.elapsed() < Duration::from_secs(10));
    assert_eq!(h.out, "700001\n");
    ok(
        &mut h,
        "var n = document.Text.length; OutputBar.writeln(n);",
    );
    assert!(h.out.contains("Aviso: document.Text copia"), "{}", h.out);
    assert!(h.out.ends_with("70700003\n"), "{}", h.out);
}

// ----------------------------------------------------------------------
// Sample macros (samples/*.jsee)
// ----------------------------------------------------------------------

fn sample(name: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/macros/samples")
        .join(name);
    let loaded = super::source::load(&p).unwrap();
    loaded.script.main.text
}

#[test]
fn sample_replace_loop() {
    let mut h = TestHost::with("foo uno=1 Foo\nfoofoo dos=2\n");
    ok(&mut h, &sample("replace_loop.jsee"));
    assert_eq!(h.out, "cambios: 3\nregex: 2\n");
    assert_eq!(h.text(), "bar 1:uno Foo\nbarbar 2:dos\n");
}

#[test]
fn sample_lines() {
    let mut h = TestHost::with("alfa  \nbeta\t\ngamma");
    ok(&mut h, &sample("lines.jsee"));
    assert_eq!(h.text(), "1: alfa\n2: beta\n3: gamma");
    assert_eq!(h.out, "líneas: 3, con newline: \"1: alfa\\n\"\n");
}

#[test]
fn sample_selection() {
    let mut h = TestHost::with("primera línea\nalfa beta gamma\n");
    ok(&mut h, &sample("selection.jsee"));
    assert_eq!(h.out, "x=17 y=2\nsel=ea vacía=false\n");
    assert_eq!(h.text(), "primera lín\nnuevaea\nalfa <b>beta</b> gamma\n");
}

#[test]
fn sample_commands() {
    let mut h = TestHost::with("hola\nadiós");
    ok(&mut h, &sample("commands.jsee"));
    assert_eq!(h.commands, ["convert.upper", "edit.duplicate_line"]);
    let lines: Vec<&str> = h.out.lines().collect();
    assert_eq!(lines[0], "deshacer: sí");
    assert!(lines[1].starts_with("error: editor.ExecuteCommandByID(9999)"));
    assert_eq!(lines[2], "doc 1 true");
    assert!(h.text().starts_with("HOLA\n"), "{}", h.text());
}

/// The bundled samples of 0.8.0 (installed with "Instalar las macros de
/// ejemplo"): Sum, WrapTags, IPTip and ValidateXml.
#[test]
fn sample_sum() {
    let mut h = TestHost::with("a 1,5 b\n-2 y 10\n1.234,5 €\n");
    ok(&mut h, &sample("Sum.jsee"));
    assert_eq!(h.out, "Suma: 1244  (4 números, media 311)\n");
    assert_eq!(h.status, "Suma: 1244 (4 números)");
}

#[test]
fn sample_wrap_tags() {
    let mut h = TestHost::with("uno dos tres");
    h.answers.push_back(json!("a href=\"x\""));
    let src = format!(
        "document.selection.SetActivePoint(eePosLogical, 6, 1);\n{}",
        sample("WrapTags.jsee")
    );
    ok(&mut h, &src);
    assert_eq!(h.text(), "uno <a href=\"x\">dos</a> tres");
    let mut h = TestHost::with("x");
    h.answers.push_back(json!("1mal"));
    ok(&mut h, &sample("WrapTags.jsee"));
    assert_eq!(h.text(), "x");
    assert!(matches!(&h.asked[1], Ask::Alert(m) if m.contains("no válido")));
}

#[test]
fn sample_ip_tip() {
    let mut h = TestHost::with("gw 192.168.1.10/24 ok\n");
    let src = format!(
        "document.selection.SetActivePoint(eePosLogical, 8, 1);\n{}",
        sample("IPTip.jsee")
    );
    ok(&mut h, &src);
    let out = &h.out;
    for want in [
        "192.168.1.10/24",
        "Tipo: privada (RFC 1918)",
        "Clase: C",
        "Entero: 3232235786",
        "Hexadecimal: 0xC0A8010A",
        "Binario: 11000000.10101000.00000001.00001010",
        "Máscara: 255.255.255.0",
        "Red: 192.168.1.0/24",
        "Difusión: 192.168.1.255",
        "Equipos: 254",
    ] {
        assert!(out.contains(want), "{want}: {out}");
    }
    let mut h = TestHost::with("nada aquí");
    ok(&mut h, &sample("IPTip.jsee"));
    assert!(h.out.is_empty());
    assert!(matches!(&h.asked[0], Ask::Alert(m) if m.contains("IPv4")));
}

#[test]
fn sample_validate_xml() {
    let good = "<?xml version=\"1.0\"?>\n<!-- c -->\n<a x=\"1\" y='2'><b/>&amp;&#65;<![CDATA[<no>]]></a>\n";
    let mut h = TestHost::with(good);
    ok(&mut h, &sample("ValidateXml.jsee"));
    assert_eq!(h.out, "XML bien formado.\n");
    for (xml, want) in [
        (
            "<a>\n<b></a>",
            "Línea 2, columna 4: </a> cierra <b> (abierta en la línea 2)",
        ),
        (
            "<a x=1/>",
            "Línea 1, columna 6: Valor del atributo «x» sin comillas",
        ),
        ("<a/><b/>", "Línea 1, columna 5: Más de un elemento raíz"),
        (
            "<a>& b</a>",
            "Línea 1, columna 4: Entidad desconocida o «&» sin escapar",
        ),
        (
            "<a x='1' x='2'/>",
            "Línea 1, columna 10: Atributo «x» repetido",
        ),
        ("<a>", "Línea 1, columna 1: <a> sin cerrar"),
    ] {
        let mut h = TestHost::with(xml);
        ok(&mut h, &sample("ValidateXml.jsee"));
        assert_eq!(h.out, format!("{want}\n"), "{xml}");
    }
}

#[test]
fn utf16_files_and_includes_load() {
    let dir = std::env::temp_dir().join(format!("myedit-macro-inc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("util.js"), "function doble(x) { return x * 2; }\n").unwrap();
    let main = "#title=\"Prueba\"\n#include \"util.js\"\nOutputBar.writeln(doble(21));\nfallo();\n";
    let mut b = vec![0xFF, 0xFE];
    for u in main.encode_utf16() {
        b.extend_from_slice(&u.to_le_bytes());
    }
    std::fs::write(dir.join("main.jsee"), b).unwrap();
    let l = super::source::load(&dir.join("main.jsee")).unwrap();
    assert_eq!(l.header.title.as_deref(), Some("Prueba"));
    let mut h = TestHost::with("");
    let mut r = Runner::start(l.script, RunOptions::default(), true);
    let o = loop {
        if let Some(o) = r.pump(&mut h, Duration::from_millis(20)) {
            break o;
        }
    };
    assert_eq!(h.out, "42\n");
    let e = error_of(o);
    assert_eq!((e.file.as_deref(), e.line), (Some("main.jsee"), Some(4)));
    let _ = std::fs::remove_dir_all(&dir);
}

// ----------------------------------------------------------------------
// Record -> replay
// ----------------------------------------------------------------------

fn key(k: Key, m: Modifiers) -> Event {
    Event::Key {
        key: k,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: m,
    }
}

/// Drives a real editor frame by frame (one event per frame, like typing),
/// recording; `clicks` are selections set between frames (a mouse).
fn record(text: &str, steps: &[Result<Event, (u64, u64)>]) -> (String, Document, Editor) {
    let ctx = egui::Context::default();
    let mut doc = Document::from_text(text);
    let mut ed = Editor::default();
    let mut rec = Recorder::new();
    let frame = |events: Vec<Event>, doc: &mut Document, ed: &mut Editor, rec: &mut Recorder| {
        let input = RawInput {
            events,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            focused: true,
            ..Default::default()
        };
        let mut o = ctx.run_ui(input, |ui| {
            let evs = ui.input(|i| i.events.clone());
            if ui.memory(|m| m.has_focus(Editor::id())) {
                rec.before_frame(&evs, doc, ed);
            }
            let ds = crate::display::DisplaySettings::default();
            let display = crate::display::ViewOptions::new(&ds, false, 0);
            let cfg = ViewConfig {
                font_size: 14.0,
                wrap: false,
                matches: &[],
                squiggles: &[],
                request_focus: true,
                interactive: true,
                read_only: None,
                marks: &[],
                bookmarks: None,
                hits: None,
                scroll_marks: false,
                minimap: false,
                display: &display,
                pane: 0,
                passive: false,
                compare: None,
            };
            egui::CentralPanel::default().show(ui, |ui| ed.show(ui, doc, &cfg));
            rec.after_frame(1, doc, ed);
        });
        o.textures_delta.clear();
    };
    frame(Vec::new(), &mut doc, &mut ed, &mut rec);
    frame(Vec::new(), &mut doc, &mut ed, &mut rec);
    for s in steps {
        match s {
            Ok(ev) => frame(vec![ev.clone()], &mut doc, &mut ed, &mut rec),
            Err((a, h)) => {
                ed.set_selection_ranges(&mut doc, &[*a..*h], 0);
                frame(Vec::new(), &mut doc, &mut ed, &mut rec);
            }
        }
    }
    (rec.finish(), doc, ed)
}

fn replay(text: &str, script: &str) -> TestHost {
    let mut h = TestHost::with(text);
    let o = run(&mut h, script);
    assert_eq!(o, Outcome::Done, "{script}");
    h
}

#[test]
fn recorded_macros_replay_identically() {
    let n = Modifiers::NONE;
    let sh = Modifiers::SHIFT;
    let ctrl = Modifiers::COMMAND;
    let t = |s: &str| Ok(Event::Text(s.into()));
    let k = |k: Key, m: Modifiers| Ok(key(k, m));
    let text = "    primera línea\n\tsegunda\ncorta\nla última línea larga";
    let steps = vec![
        k(Key::End, n),
        t("!"),
        k(Key::Enter, n),
        t("nueva"),
        k(Key::Home, n),
        k(Key::Home, n),
        k(Key::ArrowDown, n),
        k(Key::ArrowDown, n),
        k(Key::ArrowDown, n),
        k(Key::ArrowRight, ctrl),
        k(Key::ArrowRight, sh),
        k(Key::ArrowRight, sh),
        t("XY"),
        k(Key::Backspace, n),
        k(Key::Backspace, ctrl),
        k(Key::ArrowUp, n),
        k(Key::End, sh),
        k(Key::Delete, n),
        Err((3, 9)),
        t("[clic]"),
        k(Key::End, ctrl),
        t(" fin"),
        k(Key::Home, ctrl | sh),
        k(Key::ArrowLeft, n),
        Ok(Event::Paste("pegado\r\n".into())),
        k(Key::Tab, n),
    ];
    let (script, doc, ed) = record(text, &steps);
    assert!(
        script.contains("document.selection.Text = \"!\";"),
        "{script}"
    );
    assert!(
        script.contains("SetActivePoint(eePosLogical"),
        "el clic se graba: {script}"
    );
    assert!(script.contains("document.selection.NewLine();"), "{script}");
    let h = replay(text, &script);
    let want = doc.text(0..doc.byte_len()).into_owned();
    assert_eq!(h.text(), want, "{script}");
    let got = (h.tabs[0].2.anchor(), h.tabs[0].2.caret());
    assert_eq!(got, (ed.anchor(), ed.caret()), "{script}");
}

#[test]
fn recorder_writes_commands_and_find() {
    let mut r = Recorder::new();
    r.command("edit.undo");
    r.command("convert.upper");
    r.command("edit.duplicate_line");
    r.command("macro.record");
    r.find(
        "a\"b",
        &super::recorder::FindOpts {
            match_case: true,
            ..Default::default()
        },
        false,
    );
    r.replace_all(
        "(x)",
        "$1-x",
        &super::recorder::FindOpts {
            regex: true,
            ..Default::default()
        },
    );
    let s = r.finish();
    assert!(s.contains("document.Undo();"));
    assert!(s.contains("editor.ExecuteCommandByID(4149);  // convert.upper"));
    assert!(s.contains("editor.ExecuteCommandByID(4328);  // edit.duplicate_line"));
    assert!(!s.contains("macro.record"));
    assert!(s.contains(
        "document.selection.Find(\"a\\\"b\", eeFindNext | eeFindReplaceCase | eeFindAround);"
    ));
    assert!(s.contains(
        "document.selection.Replace(\"(x)\", \"$1-x\", eeFindReplaceRegExp | eeReplaceAll);"
    ));
    // The generated script is valid JavaScript for the engine.
    let mut h = TestHost::with("a\"b x");
    ok(&mut h, &s.replace("document.Undo();", ""));
}

// ----------------------------------------------------------------------
// EmEditor's bundled macros (local only)
// ----------------------------------------------------------------------

/// Loads every macro of EmEditor's `Macros` folder (when installed) and
/// reports the object-model members each one uses that My Edit lacks, and
/// how a run ends. Never modifies those files.
///
/// `cargo test -p myedit-app emeditor_bundled -- --ignored --nocapture`
/// (or set `MYEDIT_EMEDITOR_MACROS` to another folder).
#[test]
#[ignore = "solo en local: necesita EmEditor instalado"]
fn emeditor_bundled_macros_report() {
    let dir = std::env::var_os("MYEDIT_EMEDITOR_MACROS")
        .map(PathBuf::from)
        .or_else(super::library::detect_emeditor_folder);
    let Some(dir) = dir else {
        eprintln!("EmEditor no está instalado: nada que comprobar");
        return;
    };
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("jsee"))
        })
        .collect();
    files.sort();
    let known = known_members();
    println!("Macros de EmEditor en {}", dir.display());
    for f in files {
        let loaded = match super::source::load(&f) {
            Ok(l) => l,
            Err(e) => {
                println!("{}: no se carga: {e}", f.display());
                continue;
            }
        };
        let missing = missing_members(&loaded.script.main.text, &known);
        let mut h = TestHost::with("192.168.1.10 10 20 30\n<root><a/></root>\n");
        let t = &mut h.tabs[0];
        t.2.set_selection_ranges(&mut t.1, &[0..12], 0);
        let o = run_with(
            &mut h,
            &loaded.script.main.text,
            RunOptions {
                timeout: Some(Duration::from_secs(5)),
                ..Default::default()
            },
        );
        let o = match o {
            Outcome::Error(e) => format!("error: {e}"),
            o => format!("{o:?}"),
        };
        println!(
            "{:<22} faltan: {:<60} resultado: {o}",
            super::source::file_name(&f),
            if missing.is_empty() {
                "—".to_string()
            } else {
                missing.join(", ")
            }
        );
    }
}

/// Members the prelude defines, per object (`editor.ExecuteCommandByID`).
fn known_members() -> Vec<String> {
    let mut h = TestHost::with("");
    let src = r#"
        var out = [];
        function walk(label, o) {
            for (var p = o; p && p !== Object.prototype; p = Object.getPrototypeOf(p))
                Object.getOwnPropertyNames(p).forEach(function (k) { out.push(label + "." + k.toLowerCase()); });
        }
        walk("editor", editor); walk("document", document); walk("selection", document.selection);
        walk("outputbar", OutputBar); walk("shell", shell); walk("clipboarddata", clipboardData);
        walk("documents", editor.Documents);
        OutputBar.Write(out.join("\n"));
    "#;
    assert_eq!(run(&mut h, src), Outcome::Done);
    h.out.lines().map(str::to_string).collect()
}

/// `object.Member` uses in `src` that are not in `known`.
fn missing_members(src: &str, known: &[String]) -> Vec<String> {
    let mut miss = Vec::new();
    let objs = [
        ("editor.documents.", "documents"),
        ("document.selection.", "selection"),
        ("editor.", "editor"),
        ("document.", "document"),
        ("outputbar.", "outputbar"),
        ("shell.", "shell"),
        ("clipboarddata.", "clipboarddata"),
    ];
    let lower = src.to_lowercase();
    for (i, _) in lower.match_indices('.') {
        for (prefix, label) in objs {
            let start = i + 1 - prefix.len().min(i + 1);
            if !lower[..=i].ends_with(prefix) {
                continue;
            }
            let before = lower[..start].chars().last();
            if before.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.') {
                continue;
            }
            let member: String = lower[i + 1..]
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            let key = format!("{label}.{member}");
            if !member.is_empty()
                && member != "selection"
                && member != "documents"
                && !known.contains(&key)
                && !miss.contains(&key)
            {
                miss.push(key);
            }
            break;
        }
    }
    miss
}

#[test]
fn missing_member_scan() {
    let known = known_members();
    assert!(known.contains(&"editor.executecommandbyid".to_string()));
    let m = missing_members(
        "editor.ExecutePlugin(1); editor.Foo(); document.selection.Bar = 1; mydocument.Baz; document.selection.Text",
        &known,
    );
    assert_eq!(m, ["editor.foo", "selection.bar"]);
}

#[cfg(windows)]
#[test]
fn activex_objects_work_on_windows() {
    let mut h = TestHost::with("x");
    let o = run(
        &mut h,
        "var d = new ActiveXObject('Scripting.Dictionary');
         d.Add('uno', 1); d.Add('dos', 'II');
         var keys = []; for (var e = new Enumerator(d); !e.atEnd(); e.moveNext()) keys.push(e.item());
         var fso = new ActiveXObject('Scripting.FileSystemObject');
         document.write(d.Count + ':' + d.Item('dos') + ':' + keys.join(',') + ':' + d.Exists('tres') + ':' + typeof fso.GetTempName());",
    );
    assert_eq!(o, Outcome::Done, "{o:?}");
    assert_eq!(h.text(), "2:II:uno,dos:false:stringx");
}
