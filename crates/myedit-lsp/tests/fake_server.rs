//! Protocol tests against the bundled fake language server
//! (`src/bin/fake_lsp.rs`): no real server needed.
//!
//! The env-gated `rust_analyzer_smoke` test talks to a real rust-analyzer
//! (`MYEDIT_LSP_SMOKE=1`, rust-analyzer on PATH).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use myedit_lsp::position::{LineIndex, LspRange, PositionEncoding};
use myedit_lsp::sync::DocSync;
use myedit_lsp::types;
use myedit_lsp::{Client, Event, ServerConfig, State};
use serde_json::{json, Value};

fn fake_exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_myedit-fake-lsp"))
}

fn config(enc: Option<&str>) -> ServerConfig {
    let mut c = ServerConfig {
        name: "fake".into(),
        languages: vec!["rust".into()],
        command: fake_exe().to_string_lossy().into_owned(),
        ..Default::default()
    };
    if let Some(e) = enc {
        c.env.insert("MYEDIT_FAKE_LSP_ENCODING".into(), e.into());
    }
    c
}

thread_local! {
    /// Events polled but not consumed yet (one test per thread).
    static BACKLOG: std::cell::RefCell<std::collections::VecDeque<Event>> = Default::default();
}

/// Collects events until `pred` matches one (10 s timeout); later events
/// of the same batch are kept for the next call.
fn wait_for(c: &mut Client, mut pred: impl FnMut(&Event) -> bool) -> (Event, Vec<Event>) {
    let t0 = Instant::now();
    let mut seen = Vec::new();
    loop {
        let mut batch: std::collections::VecDeque<Event> =
            BACKLOG.with(|b| std::mem::take(&mut *b.borrow_mut()));
        batch.extend(c.poll());
        while let Some(e) = batch.pop_front() {
            if pred(&e) {
                BACKLOG.with(|b| *b.borrow_mut() = batch);
                return (e, seen);
            }
            seen.push(e);
        }
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "timeout; seen {seen:?}; stderr {:?}",
            c.stderr_tail()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn result_of(c: &mut Client, id: i64) -> Value {
    match wait_for(
        c,
        |e| matches!(e, Event::Response { id: i, .. } if *i == id),
    )
    .0
    {
        Event::Response { result, .. } => result.expect("ok response"),
        _ => unreachable!(),
    }
}

fn start(dir: &Path, enc: Option<&str>) -> Client {
    let cfg = config(enc);
    let exe = PathBuf::from(&cfg.command);
    let mut c = Client::start(cfg, &exe, dir, Arc::new(|| {})).expect("spawn fake server");
    wait_for(&mut c, |e| matches!(e, Event::Initialized));
    assert_eq!(c.state, State::Ready);
    c
}

fn pos(doc: &DocSync, off: usize, enc: PositionEncoding) -> Value {
    doc.index().position(doc.text(), off, enc).to_json()
}

fn tdp(doc: &DocSync, off: usize, enc: PositionEncoding) -> Value {
    json!({"textDocument": {"uri": doc.uri}, "position": pos(doc, off, enc)})
}

fn offsets(doc: &DocSync, r: LspRange, enc: PositionEncoding) -> std::ops::Range<usize> {
    doc.index().offsets(doc.text(), r, enc)
}

const TEXT: &str = "struct Punto😀 {\n    fn norma(&self) {}\n}\nfn principal() {\n    let 名前 = \"🎉\"; error TODO\n    norma(); principal();   \n}\n";

/// Incremental sync, diagnostics, navigation, symbols, completion... in
/// one session, with UTF-16 (default) or UTF-8 positions.
fn session(enc_name: Option<&str>) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("main.rs");
    let mut c = start(dir.path(), enc_name);
    let enc = c.caps.encoding;
    assert_eq!(
        enc,
        if enc_name == Some("utf-8") {
            PositionEncoding::Utf8
        } else {
            PositionEncoding::Utf16
        }
    );
    assert_eq!(c.caps.sync_kind, 2);
    assert_eq!(c.caps.completion_triggers, ["."]);
    assert!(c.caps.has("renameProvider"));

    let uri = myedit_lsp::uri::from_path(&file);
    let mut doc = DocSync::new(uri.clone(), "rust".into(), TEXT.into());
    c.notify("textDocument/didOpen", doc.did_open());

    // Diagnostics: the ranges must point at "error" and "TODO" even after
    // emoji and CJK characters on the same line.
    let (ev, _) = wait_for(
        &mut c,
        |e| matches!(e, Event::Notification { method, .. } if method == "textDocument/publishDiagnostics"),
    );
    let Event::Notification { params, .. } = ev else {
        unreachable!()
    };
    let (duri, diags) = types::parse_publish_diagnostics(&params).unwrap();
    assert_eq!(duri, uri);
    assert_eq!(diags.len(), 2);
    for d in &diags {
        let r = offsets(&doc, d.range, enc);
        assert_eq!(&doc.text()[r], d.code.as_deref().unwrap());
    }

    // Several incremental edits around multi-byte characters.
    let mut text = TEXT.to_string();
    let edits: [(&str, &str); 5] = [
        ("🎉", "🎉✨"),
        ("名前", "名前前"),
        ("Punto😀", "Punto😀😀"),
        ("error", "errores"),
        ("TODO\n", "TODO\r\n"),
    ];
    for (from, to) in edits {
        text = text.replacen(from, to, 1);
        let p = doc.update(text.clone(), true, enc).expect("changed");
        assert!(p["contentChanges"][0].get("range").is_some(), "incremental");
        c.notify("textDocument/didChange", p);
    }
    let id = c.request("fake/text", json!({"uri": uri}));
    assert_eq!(result_of(&mut c, id), json!(text), "server copy matches");

    // Hover on the CJK identifier.
    let off = doc.text().find("名前前").unwrap() + 3;
    let id = c.request("textDocument/hover", tdp(&doc, off, enc));
    let h = result_of(&mut c, id);
    assert!(types::markup_text(&h["contents"]).contains("**名前前**"));
    let hr = offsets(&doc, LspRange::from_json(&h["range"]).unwrap(), enc);
    assert_eq!(&doc.text()[hr], "名前前");

    // Definition and references of "norma".
    let call = doc.text().find("norma()").unwrap();
    let id = c.request("textDocument/definition", tdp(&doc, call + 2, enc));
    let locs = types::parse_locations(&result_of(&mut c, id));
    assert_eq!(locs.len(), 1);
    let r = offsets(&doc, locs[0].range, enc);
    assert_eq!(r.start, doc.text().find("norma(&self)").unwrap());
    let id = c.request(
        "textDocument/references",
        json!({"textDocument": {"uri": uri}, "position": pos(&doc, call, enc),
               "context": {"includeDeclaration": true}}),
    );
    assert_eq!(types::parse_locations(&result_of(&mut c, id)).len(), 2);

    // Document symbols (hierarchical) and workspace symbols.
    let id = c.request(
        "textDocument/documentSymbol",
        json!({"textDocument": {"uri": uri}}),
    );
    let syms = types::parse_symbols(&result_of(&mut c, id));
    let names: Vec<(&str, u32)> = syms.iter().map(|s| (s.name.as_str(), s.depth)).collect();
    assert_eq!(names, [("Punto", 0), ("norma", 1), ("principal", 0)]);
    let sel = offsets(&doc, syms[2].selection, enc);
    assert_eq!(&doc.text()[sel], "principal");
    let id = c.request("workspace/symbol", json!({"query": "norm"}));
    let ws = types::parse_symbols(&result_of(&mut c, id));
    assert_eq!(ws.len(), 1);
    assert_eq!(ws[0].uri.as_deref(), Some(uri.as_str()));

    // Rename produces a workspace edit for every occurrence.
    let id = c.request(
        "textDocument/rename",
        json!({"textDocument": {"uri": uri}, "position": pos(&doc, call, enc), "newName": "módulo"}),
    );
    let we = types::WorkspaceEdit::parse(&result_of(&mut c, id));
    assert_eq!(we.edit_count(), 2);

    // Formatting: the trailing spaces after "principal();".
    let id = c.request(
        "textDocument/formatting",
        json!({"textDocument": {"uri": uri}, "options": {"tabSize": 4, "insertSpaces": true}}),
    );
    let edits = types::parse_text_edits(&result_of(&mut c, id));
    assert_eq!(edits.len(), 1);
    let r = offsets(&doc, edits[0].range, enc);
    assert_eq!(&doc.text()[r], "   ");

    // Completion with a snippet item.
    let id = c.request("textDocument/completion", tdp(&doc, call + 3, enc));
    let (items, _) = types::parse_completion(&result_of(&mut c, id));
    let snip = items.iter().find(|i| i.label == "saludo").unwrap();
    assert!(snip.is_snippet);
    assert!(items
        .iter()
        .any(|i| i.label == "principal" && i.edit_range.is_some()));

    // Signature help: second parameter after a comma.
    let mut t2 = doc.text().to_string();
    t2.push_str("sumar(1, ");
    let p = doc.update(t2.clone(), true, enc).unwrap();
    c.notify("textDocument/didChange", p);
    let id = c.request("textDocument/signatureHelp", tdp(&doc, t2.len(), enc));
    let sh = types::parse_signature_help(&result_of(&mut c, id)).unwrap();
    let s = &sh.signatures[0];
    assert_eq!(s.active_param, Some(1));
    assert_eq!(&s.label[s.params[1].clone()], "b: i32");

    // Code actions: a quick fix with an edit, and a command whose execution
    // makes the server ask us to apply an edit.
    let err = diags
        .iter()
        .find(|d| d.code.as_deref() == Some("error"))
        .unwrap();
    let id = c.request(
        "textDocument/codeAction",
        json!({"textDocument": {"uri": uri}, "range": err.range.to_json(),
               "context": {"diagnostics": [err.raw]}}),
    );
    let acts = types::parse_code_actions(&result_of(&mut c, id));
    assert_eq!(acts.len(), 2);
    assert!(acts[0].preferred && acts[0].edit.is_some());
    let cmd = acts[1].command.clone().unwrap();
    let id = c.request(
        "workspace/executeCommand",
        json!({"command": cmd["command"], "arguments": cmd["arguments"]}),
    );
    let (ev, _) = wait_for(
        &mut c,
        |e| matches!(e, Event::Request { method, .. } if method == "workspace/applyEdit"),
    );
    let Event::Request {
        id: rid, params, ..
    } = ev
    else {
        unreachable!()
    };
    let we = types::WorkspaceEdit::parse(&params["edit"]);
    assert_eq!(we.changes[0].1[0].new_text, "// comando\n");
    c.respond(rid, json!({"applied": true}));
    result_of(&mut c, id);

    // Unknown method: an error response, not a hang.
    let id = c.request("textDocument/nada", json!({}));
    match wait_for(
        &mut c,
        |e| matches!(e, Event::Response { id: i, .. } if *i == id),
    )
    .0
    {
        Event::Response { result, .. } => assert_eq!(result.unwrap_err().code, -32601),
        _ => unreachable!(),
    }

    // Clean shutdown.
    c.shutdown();
    wait_for(&mut c, |e| matches!(e, Event::Exited(_)));
    assert_eq!(c.state, State::Exited);
}

#[test]
fn full_session_utf16() {
    session(None);
}

#[test]
fn full_session_utf8_negotiated() {
    session(Some("utf-8"));
}

#[test]
fn requests_before_initialize_are_queued() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(None);
    let exe = PathBuf::from(&cfg.command);
    let mut c = Client::start(cfg, &exe, dir.path(), Arc::new(|| {})).unwrap();
    // Sent while still starting.
    let doc = DocSync::new("file:///x.rs".into(), "rust".into(), "fn a() {}".into());
    c.notify("textDocument/didOpen", doc.did_open());
    let id = c.request("fake/text", json!({"uri": "file:///x.rs"}));
    assert_eq!(result_of(&mut c, id), json!("fn a() {}"));
}

#[test]
fn crash_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(None);
    // A process that is not a language server: exits at once.
    let exe = if cfg!(windows) {
        PathBuf::from(std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".into()))
    } else {
        PathBuf::from("/bin/sh")
    };
    cfg.args = if cfg!(windows) {
        vec!["/c".into(), "echo roto 1>&2".into()]
    } else {
        vec!["-c".into(), "echo roto >&2".into()]
    };
    let mut c = Client::start(cfg, &exe, dir.path(), Arc::new(|| {})).unwrap();
    let (ev, _) = wait_for(&mut c, |e| matches!(e, Event::Exited(_)));
    let Event::Exited(why) = ev else {
        unreachable!()
    };
    assert!(!why.is_empty());
    assert!(!c.is_alive());
}

#[test]
fn line_index_matches_server_view() {
    // Sanity check of the shared helpers used above.
    let idx = LineIndex::new(TEXT);
    assert_eq!(idx.line_count(), 8);
}

/// Smoke test against a real rust-analyzer (opt-in: it is slow).
#[test]
fn rust_analyzer_smoke() {
    if std::env::var_os("MYEDIT_LSP_SMOKE").is_none() {
        eprintln!("rust_analyzer_smoke: define MYEDIT_LSP_SMOKE=1 para ejecutarla");
        return;
    }
    let Some(exe) = myedit_lsp::config::find_executable("rust-analyzer") else {
        eprintln!("rust-analyzer no está en el PATH");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"humo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let src = "fn doble(x: i32) -> i32 { x * 2 }\n\nfn main() {\n    let 名 = \"😀\";\n    println!(\"{} {}\", 名, doble(2));\n}\n";
    let file = dir.path().join("src/main.rs");
    std::fs::write(&file, src).unwrap();
    let cfg = myedit_lsp::config::default_servers()
        .into_iter()
        .find(|s| s.name == "rust-analyzer")
        .unwrap();
    let mut c = Client::start(cfg, &exe, dir.path(), Arc::new(|| {})).unwrap();
    wait_for(&mut c, |e| matches!(e, Event::Initialized));
    let enc = c.caps.encoding;
    let doc = DocSync::new(myedit_lsp::uri::from_path(&file), "rust".into(), src.into());
    c.notify("textDocument/didOpen", doc.did_open());
    let id = c.request(
        "textDocument/documentSymbol",
        json!({"textDocument": {"uri": doc.uri}}),
    );
    let t0 = Instant::now();
    let syms = loop {
        let ev = c.poll();
        if let Some(r) = ev.into_iter().find_map(|e| match e {
            Event::Response { id: i, result, .. } if i == id => Some(result),
            _ => None,
        }) {
            break types::parse_symbols(&r.unwrap());
        }
        assert!(
            t0.elapsed() < Duration::from_secs(120),
            "rust-analyzer no respondió"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let names: Vec<&str> = syms.iter().map(|s| s.name.as_str()).collect();
    assert!(
        names.contains(&"doble") && names.contains(&"main"),
        "{names:?}"
    );
    // Definition of `doble` from the call (after a CJK identifier and an
    // emoji on the line before), retried while the project loads.
    let call = src.rfind("doble").unwrap() + 1;
    let t0 = Instant::now();
    loop {
        let id = c.request("textDocument/definition", tdp(&doc, call, enc));
        let r = loop {
            if let Some(r) = c.poll().into_iter().find_map(|e| match e {
                Event::Response { id: i, result, .. } if i == id => Some(result),
                _ => None,
            }) {
                break r;
            }
            std::thread::sleep(Duration::from_millis(20));
            assert!(t0.elapsed() < Duration::from_secs(180), "sin definición");
        };
        let locs = r.map(|v| types::parse_locations(&v)).unwrap_or_default();
        if let Some(l) = locs.first() {
            let range = offsets(&doc, l.range, enc);
            assert_eq!(&src[range.start..range.start + 5], "doble");
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    c.shutdown();
}
