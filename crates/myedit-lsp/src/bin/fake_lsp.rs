//! A tiny language server for tests (protocol tests of `myedit-lsp` and the
//! app e2e). Never shipped.
//!
//! It keeps the open documents (incremental sync) and answers with simple
//! word-based rules:
//!
//! * diagnostics: every `error` is an Error, every `TODO` a Warning;
//! * hover: `**palabra**` (and the line number);
//! * definition: the first `fn <palabra>` / `def <palabra>` line (else the
//!   first occurrence); references: every occurrence;
//! * documentSymbol: `struct X` (with nested indented `fn y`) and `fn z`;
//!   workspace/symbol: those of every open document matching the query;
//! * rename: every occurrence; formatting: trailing spaces removed;
//! * completion: the document's words plus a snippet item `saludo`;
//! * signatureHelp: `sumar(a: i32, b: i32)` with the active parameter;
//! * codeAction: a quick fix replacing `error` by `ok`, and a command that
//!   makes the server send `workspace/applyEdit`;
//! * `fake/text`: the server's copy of a document (to check the sync).
//!
//! `MYEDIT_FAKE_LSP_ENCODING=utf-8` makes it pick UTF-8 positions when the
//! client offers them; by default it keeps UTF-16.

use std::collections::BTreeMap;
use std::io::{self, BufReader, Write};

use myedit_lsp::jsonrpc::{self, Message};
use myedit_lsp::position::{LineIndex, LspRange, PositionEncoding};
use myedit_lsp::sync::apply_changes;
use serde_json::{json, Value};

struct Server {
    docs: BTreeMap<String, String>,
    enc: PositionEncoding,
    out: io::Stdout,
    next_id: i64,
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Byte ranges of whole-word occurrences of `w`.
fn occurrences(text: &str, w: &str) -> Vec<std::ops::Range<usize>> {
    if w.is_empty() {
        return Vec::new();
    }
    text.match_indices(w)
        .filter(|(i, _)| {
            let before = text[..*i].chars().next_back().is_none_or(|c| !is_word(c));
            let after = text[i + w.len()..]
                .chars()
                .next()
                .is_none_or(|c| !is_word(c));
            before && after
        })
        .map(|(i, _)| i..i + w.len())
        .collect()
}

fn word_at(text: &str, off: usize) -> Option<(std::ops::Range<usize>, &str)> {
    let mut s = off.min(text.len());
    while s > 0 && !text.is_char_boundary(s) {
        s -= 1;
    }
    let mut a = s;
    while let Some(c) = text[..a].chars().next_back().filter(|c| is_word(*c)) {
        a -= c.len_utf8();
    }
    let mut b = s;
    while let Some(c) = text[b..].chars().next().filter(|c| is_word(*c)) {
        b += c.len_utf8();
    }
    (b > a).then(|| (a..b, &text[a..b]))
}

impl Server {
    fn send(&mut self, v: Value) {
        let mut o = self.out.lock();
        let _ = jsonrpc::write_message(&mut o, &v);
        let _ = o.flush();
    }

    fn range(&self, text: &str, r: std::ops::Range<usize>) -> Value {
        LineIndex::new(text).range(text, r, self.enc).to_json()
    }

    fn offset(&self, text: &str, pos: &Value) -> usize {
        let p = myedit_lsp::Position::from_json(pos).unwrap_or_default();
        LineIndex::new(text).offset(text, p, self.enc)
    }

    fn doc_pos(&self, params: &Value) -> Option<(String, usize)> {
        let uri = params["textDocument"]["uri"].as_str()?.to_string();
        let text = self.docs.get(&uri)?;
        let off = self.offset(text, &params["position"]);
        Some((uri, off))
    }

    fn publish(&mut self, uri: &str) {
        let Some(text) = self.docs.get(uri).cloned() else {
            return;
        };
        let mut diags = Vec::new();
        for (w, sev, msg) in [
            ("error", 1, "Aquí hay un error"),
            ("TODO", 2, "Tarea pendiente"),
        ] {
            for r in occurrences(&text, w) {
                diags.push(json!({"range": self.range(&text, r), "severity": sev,
                    "message": msg, "source": "fake-lsp", "code": w}));
            }
        }
        self.send(jsonrpc::notification(
            "textDocument/publishDiagnostics",
            json!({"uri": uri, "diagnostics": diags}),
        ));
    }

    fn symbols(&self, text: &str) -> Vec<Value> {
        let idx = LineIndex::new(text);
        let mut out: Vec<Value> = Vec::new();
        for l in 0..idx.line_count() {
            let r = idx.line_range(text, l).unwrap();
            let line = &text[r.clone()];
            let trimmed = line.trim_start();
            let indent = line.len() - trimmed.len();
            for (kw, kind) in [("struct ", 23), ("fn ", 12), ("def ", 12)] {
                let Some(rest) = trimmed.strip_prefix(kw) else {
                    continue;
                };
                let name: String = rest.chars().take_while(|c| is_word(*c)).collect();
                if name.is_empty() {
                    continue;
                }
                let ns = r.start + indent + kw.len();
                let sym = json!({"name": name, "kind": if indent > 0 && kind == 12 { 6 } else { kind },
                    "detail": trimmed.trim_end_matches('{').trim(),
                    "range": self.range(text, r.clone()),
                    "selectionRange": self.range(text, ns..ns + name.len()), "children": []});
                match out.last_mut() {
                    Some(parent) if indent > 0 && parent["kind"] == 23 => {
                        parent["children"].as_array_mut().unwrap().push(sym)
                    }
                    _ => out.push(sym),
                }
            }
        }
        out
    }

    fn handle(&mut self, id: Value, method: &str, p: &Value) -> Option<Value> {
        Some(match method {
            "initialize" => {
                let offered: Vec<&str> = p["capabilities"]["general"]["positionEncodings"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let want = std::env::var("MYEDIT_FAKE_LSP_ENCODING").unwrap_or_default();
                if want == "utf-8" && offered.contains(&"utf-8") {
                    self.enc = PositionEncoding::Utf8;
                }
                json!({"serverInfo": {"name": "fake-lsp"}, "capabilities": {
                    "positionEncoding": self.enc.name(),
                    "textDocumentSync": {"openClose": true, "change": 2, "save": true},
                    "hoverProvider": true, "definitionProvider": true, "referencesProvider": true,
                    "documentSymbolProvider": true, "workspaceSymbolProvider": true,
                    "renameProvider": true, "documentFormattingProvider": true,
                    "documentRangeFormattingProvider": true,
                    "completionProvider": {"triggerCharacters": ["."]},
                    "signatureHelpProvider": {"triggerCharacters": ["(", ","]},
                    "codeActionProvider": true,
                    "executeCommandProvider": {"commands": ["fake.insertar"]}}})
            }
            "shutdown" => Value::Null,
            "fake/text" => {
                let uri = p["uri"].as_str().unwrap_or("");
                json!(self.docs.get(uri))
            }
            "textDocument/hover" => {
                let (uri, off) = self.doc_pos(p)?;
                let text = &self.docs[&uri];
                match word_at(text, off) {
                    Some((r, w)) => {
                        let line = LineIndex::new(text).line_of(r.start) + 1;
                        json!({"contents": {"kind": "markdown",
                            "value": format!("**{w}**\n\nlínea {line}")},
                            "range": self.range(text, r)})
                    }
                    None => Value::Null,
                }
            }
            "textDocument/definition" => {
                let (uri, off) = self.doc_pos(p)?;
                let text = &self.docs[&uri];
                let (_, w) = word_at(text, off)?;
                let occ = occurrences(text, w);
                let def = occ
                    .iter()
                    .find(|r| {
                        let before = text[..r.start].trim_end();
                        before.ends_with("fn") || before.ends_with("def")
                    })
                    .or(occ.first())
                    .cloned()?;
                json!([{"uri": uri, "range": self.range(text, def)}])
            }
            "textDocument/references" => {
                let (uri, off) = self.doc_pos(p)?;
                let text = &self.docs[&uri];
                let (_, w) = word_at(text, off)?;
                let v: Vec<Value> = occurrences(text, w)
                    .into_iter()
                    .map(|r| json!({"uri": uri, "range": self.range(text, r)}))
                    .collect();
                json!(v)
            }
            "textDocument/documentSymbol" => {
                let uri = p["textDocument"]["uri"].as_str()?;
                json!(self.symbols(self.docs.get(uri)?))
            }
            "workspace/symbol" => {
                let q = p["query"].as_str().unwrap_or("").to_lowercase();
                let mut v = Vec::new();
                for (uri, text) in &self.docs {
                    let mut flat = Vec::new();
                    for s in self.symbols(text) {
                        flat.extend(s["children"].as_array().cloned().unwrap_or_default());
                        flat.push(s);
                    }
                    for s in flat {
                        if s["name"].as_str().unwrap_or("").to_lowercase().contains(&q) {
                            v.push(json!({"name": s["name"], "kind": s["kind"],
                                "location": {"uri": uri, "range": s["selectionRange"]}}));
                        }
                    }
                }
                json!(v)
            }
            "textDocument/rename" => {
                let (uri, off) = self.doc_pos(p)?;
                let text = &self.docs[&uri];
                let (_, w) = word_at(text, off)?;
                let new = p["newName"].as_str().unwrap_or("x");
                let edits: Vec<Value> = occurrences(text, w)
                    .into_iter()
                    .map(|r| json!({"range": self.range(text, r), "newText": new}))
                    .collect();
                json!({"changes": {uri: edits}})
            }
            "textDocument/formatting" | "textDocument/rangeFormatting" => {
                let uri = p["textDocument"]["uri"].as_str()?;
                let text = self.docs.get(uri)?;
                let idx = LineIndex::new(text);
                let lim = p
                    .get("range")
                    .and_then(LspRange::from_json)
                    .map(|r| idx.offsets(text, r, self.enc));
                let mut edits = Vec::new();
                for l in 0..idx.line_count() {
                    let r = idx.line_range(text, l).unwrap();
                    if let Some(lim) = &lim {
                        if r.end < lim.start || r.start > lim.end {
                            continue;
                        }
                    }
                    let line = &text[r.clone()];
                    let t = line.trim_end_matches([' ', '\t']);
                    if t.len() < line.len() {
                        edits.push(json!({"range": self.range(text, r.start + t.len()..r.end), "newText": ""}));
                    }
                }
                json!(edits)
            }
            "textDocument/completion" => {
                let (uri, off) = self.doc_pos(p)?;
                let text = &self.docs[&uri];
                let mut words: Vec<String> = Vec::new();
                for w in text.split(|c: char| !is_word(c)) {
                    if w.chars().count() >= 3 && !words.iter().any(|x| x == w) {
                        words.push(w.to_string());
                    }
                }
                let cur = word_at(text, off).map(|(r, _)| r).unwrap_or(off..off);
                let rng = self.range(text, cur.start..off);
                let mut items: Vec<Value> = words
                    .into_iter()
                    .map(|w| json!({"label": w, "kind": 6, "textEdit": {"range": rng, "newText": w}}))
                    .collect();
                items.push(json!({"label": "saludo", "kind": 15, "insertTextFormat": 2,
                    "insertText": "println!(\"${1:hola}, {}\", ${2:nombre});$0",
                    "detail": "fragmento de prueba", "documentation": "Imprime un *saludo*."}));
                json!({"isIncomplete": false, "items": items})
            }
            "textDocument/signatureHelp" => {
                let (uri, off) = self.doc_pos(p)?;
                let text = &self.docs[&uri];
                let open = text[..off].rfind('(')?;
                if text[open..off].contains(')') {
                    return Some(Value::Null);
                }
                let n = text[open..off].matches(',').count();
                json!({"signatures": [{"label": "sumar(a: i32, b: i32) -> i32",
                    "documentation": "Suma dos números.",
                    "parameters": [{"label": "a: i32"}, {"label": [14, 20]}]}],
                    "activeSignature": 0, "activeParameter": n})
            }
            "textDocument/codeAction" => {
                let uri = p["textDocument"]["uri"].as_str()?.to_string();
                self.docs.get(&uri)?;
                let mut acts = Vec::new();
                for d in p["context"]["diagnostics"].as_array().into_iter().flatten() {
                    if d["code"] == "error" {
                        acts.push(json!({"title": "Reemplazar «error» por «ok»", "kind": "quickfix",
                            "diagnostics": [d], "isPreferred": true,
                            "edit": {"changes": {uri.clone(): [{"range": d["range"], "newText": "ok"}]}}}));
                    }
                }
                acts.push(json!({"title": "Insertar comentario (comando)", "kind": "source",
                    "command": {"title": "Insertar", "command": "fake.insertar", "arguments": [uri]}}));
                json!(acts)
            }
            "workspace/executeCommand" => {
                let uri = p["arguments"][0].as_str().unwrap_or("").to_string();
                let id = self.next_id;
                self.next_id += 1;
                let zero = json!({"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}});
                self.send(jsonrpc::request(
                    id,
                    "workspace/applyEdit",
                    json!({"label": "fake",
                    "edit": {"changes": {uri: [{"range": zero, "newText": "// comando\n"}]}}}),
                ));
                Value::Null
            }
            _ => return Some(jsonrpc::error_response(id, -32601, "método no soportado")),
        })
    }
}

fn main() {
    let stdin = io::stdin();
    let mut r = BufReader::new(stdin.lock());
    let mut s = Server {
        docs: BTreeMap::new(),
        enc: PositionEncoding::Utf16,
        out: io::stdout(),
        next_id: 1000,
    };
    while let Ok(Some(v)) = jsonrpc::read_message(&mut r) {
        let Some(m) = Message::classify(v) else {
            continue;
        };
        match m {
            Message::Request { id, method, params } => {
                let res = s.handle(id.clone(), &method, &params);
                let msg = match res {
                    Some(r) if r.get("jsonrpc").is_some() && r.get("error").is_some() => r,
                    Some(r) => jsonrpc::response(id, r),
                    None => jsonrpc::response(id, Value::Null),
                };
                s.send(msg);
            }
            Message::Notification { method, params } => match method.as_str() {
                "exit" => return,
                "textDocument/didOpen" => {
                    let td = &params["textDocument"];
                    let uri = td["uri"].as_str().unwrap_or("").to_string();
                    s.docs
                        .insert(uri.clone(), td["text"].as_str().unwrap_or("").to_string());
                    s.publish(&uri);
                }
                "textDocument/didChange" => {
                    let uri = params["textDocument"]["uri"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    let enc = s.enc;
                    if let Some(t) = s.docs.get_mut(&uri) {
                        apply_changes(t, &params["contentChanges"], enc);
                    }
                    s.publish(&uri);
                }
                "textDocument/didClose" => {
                    let uri = params["textDocument"]["uri"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    s.docs.remove(&uri);
                    s.send(jsonrpc::notification(
                        "textDocument/publishDiagnostics",
                        json!({"uri": uri, "diagnostics": []}),
                    ));
                }
                _ => {}
            },
            Message::Response { .. } => {}
        }
    }
}
