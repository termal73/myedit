//! The parts of LSP results the editor uses, parsed leniently from JSON
//! (a field of an unexpected shape is skipped, never an error).

use serde_json::Value;

use crate::position::LspRange;

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(str::to_owned)
}

fn range(v: &Value, k: &str) -> Option<LspRange> {
    LspRange::from_json(v.get(k)?)
}

/// Text of a `MarkupContent`, `MarkedString`, plain string or array of
/// them (code blocks are fenced with their language, as in Markdown).
pub fn markup_text(v: &Value) -> String {
    match v {
        Value::String(t) => t.clone(),
        Value::Array(items) => items
            .iter()
            .map(markup_text)
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        Value::Object(o) => {
            let value = o.get("value").and_then(Value::as_str).unwrap_or("");
            match o.get("language").and_then(Value::as_str) {
                Some(lang) => format!("```{lang}\n{value}\n```"),
                None => value.to_string(),
            }
        }
        _ => String::new(),
    }
}

// ----------------------------------------------------------------------
// Diagnostics
// ----------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Error = 1,
    Warning = 2,
    Information = 3,
    Hint = 4,
}

impl Severity {
    pub fn from_num(n: u64) -> Severity {
        match n {
            1 => Severity::Error,
            2 => Severity::Warning,
            3 => Severity::Information,
            _ => Severity::Hint,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Severity::Error => "Error",
            Severity::Warning => "Advertencia",
            Severity::Information => "Información",
            Severity::Hint => "Sugerencia",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Diagnostic {
    pub range: LspRange,
    pub severity: Severity,
    pub message: String,
    pub source: Option<String>,
    pub code: Option<String>,
    /// The original JSON (sent back in `codeAction` contexts).
    pub raw: Value,
}

impl Diagnostic {
    pub fn parse(v: &Value) -> Option<Diagnostic> {
        Some(Diagnostic {
            range: range(v, "range")?,
            severity: Severity::from_num(v.get("severity").and_then(Value::as_u64).unwrap_or(1)),
            message: s(v, "message").unwrap_or_default(),
            source: s(v, "source"),
            code: v.get("code").and_then(|c| match c {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            }),
            raw: v.clone(),
        })
    }
}

/// `textDocument/publishDiagnostics` params: uri and diagnostics.
pub fn parse_publish_diagnostics(p: &Value) -> Option<(String, Vec<Diagnostic>)> {
    let uri = s(p, "uri")?;
    let list = p
        .get("diagnostics")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Diagnostic::parse).collect())
        .unwrap_or_default();
    Some((uri, list))
}

// ----------------------------------------------------------------------
// Locations
// ----------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Location {
    pub uri: String,
    pub range: LspRange,
}

/// `Location`, `Location[]` or `LocationLink[]` (definition, references...).
pub fn parse_locations(v: &Value) -> Vec<Location> {
    let one = |l: &Value| -> Option<Location> {
        if let Some(uri) = s(l, "targetUri") {
            let r = range(l, "targetSelectionRange").or_else(|| range(l, "targetRange"))?;
            return Some(Location { uri, range: r });
        }
        Some(Location {
            uri: s(l, "uri")?,
            range: range(l, "range")?,
        })
    };
    match v {
        Value::Array(a) => a.iter().filter_map(one).collect(),
        Value::Object(_) => one(v).into_iter().collect(),
        _ => Vec::new(),
    }
}

// ----------------------------------------------------------------------
// Symbols
// ----------------------------------------------------------------------

/// A symbol, flattened from a `DocumentSymbol` tree (with its depth) or a
/// `SymbolInformation` list.
#[derive(Clone, Debug, PartialEq)]
pub struct Symbol {
    pub name: String,
    pub detail: Option<String>,
    pub kind: u32,
    /// Whole extent of the symbol.
    pub range: LspRange,
    /// The name (where "go to" puts the caret).
    pub selection: LspRange,
    pub depth: u32,
    pub container: Option<String>,
    /// Set for workspace symbols (and `SymbolInformation`).
    pub uri: Option<String>,
}

pub fn parse_symbols(v: &Value) -> Vec<Symbol> {
    let mut out = Vec::new();
    fn walk(v: &Value, depth: u32, container: Option<&str>, out: &mut Vec<Symbol>) {
        let Some(a) = v.as_array() else { return };
        for it in a {
            let Some(name) = s(it, "name") else { continue };
            let kind = it.get("kind").and_then(Value::as_u64).unwrap_or(0) as u32;
            if let Some(loc) = it.get("location") {
                // SymbolInformation / WorkspaceSymbol.
                let r = range(loc, "range").unwrap_or_default();
                out.push(Symbol {
                    name,
                    detail: None,
                    kind,
                    range: r,
                    selection: r,
                    depth: 0,
                    container: s(it, "containerName"),
                    uri: s(loc, "uri"),
                });
                continue;
            }
            let Some(r) = range(it, "range") else {
                continue;
            };
            let sel = range(it, "selectionRange").unwrap_or(r);
            out.push(Symbol {
                name: name.clone(),
                detail: s(it, "detail").filter(|d| !d.is_empty()),
                kind,
                range: r,
                selection: sel,
                depth,
                container: container.map(str::to_owned),
                uri: None,
            });
            if let Some(ch) = it.get("children") {
                walk(ch, depth + 1, Some(&name), out);
            }
        }
    }
    walk(v, 0, None, &mut out);
    out
}

/// Spanish name of a `SymbolKind`.
pub fn symbol_kind_name(kind: u32) -> &'static str {
    match kind {
        1 => "archivo",
        2 => "módulo",
        3 => "espacio de nombres",
        4 => "paquete",
        5 => "clase",
        6 => "método",
        7 => "propiedad",
        8 => "campo",
        9 => "constructor",
        10 => "enumeración",
        11 => "interfaz",
        12 => "función",
        13 => "variable",
        14 => "constante",
        15 => "cadena",
        16 => "número",
        17 => "booleano",
        18 => "array",
        19 => "objeto",
        20 => "clave",
        21 => "null",
        22 => "valor de enumeración",
        23 => "estructura",
        24 => "evento",
        25 => "operador",
        26 => "parámetro de tipo",
        _ => "símbolo",
    }
}

/// Spanish name of a `CompletionItemKind`.
pub fn completion_kind_name(kind: u32) -> &'static str {
    match kind {
        1 => "texto",
        2 => "método",
        3 => "función",
        4 => "constructor",
        5 => "campo",
        6 => "variable",
        7 => "clase",
        8 => "interfaz",
        9 => "módulo",
        10 => "propiedad",
        11 => "unidad",
        12 => "valor",
        13 => "enumeración",
        14 => "palabra clave",
        15 => "fragmento",
        16 => "color",
        17 => "archivo",
        18 => "referencia",
        19 => "carpeta",
        20 => "valor de enumeración",
        21 => "constante",
        22 => "estructura",
        23 => "evento",
        24 => "operador",
        25 => "parámetro de tipo",
        _ => "",
    }
}

// ----------------------------------------------------------------------
// Edits
// ----------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct TextEdit {
    pub range: LspRange,
    pub new_text: String,
}

impl TextEdit {
    pub fn parse(v: &Value) -> Option<TextEdit> {
        // InsertReplaceEdit: use the insert range.
        let r = range(v, "range").or_else(|| range(v, "insert"))?;
        Some(TextEdit {
            range: r,
            new_text: s(v, "newText").unwrap_or_default(),
        })
    }
}

pub fn parse_text_edits(v: &Value) -> Vec<TextEdit> {
    v.as_array()
        .map(|a| a.iter().filter_map(TextEdit::parse).collect())
        .unwrap_or_default()
}

/// Edits per document. File create / rename / delete operations are not
/// applied: they are counted in `skipped`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WorkspaceEdit {
    pub changes: Vec<(String, Vec<TextEdit>)>,
    pub skipped: usize,
}

impl WorkspaceEdit {
    pub fn parse(v: &Value) -> WorkspaceEdit {
        let mut w = WorkspaceEdit::default();
        if let Some(dc) = v.get("documentChanges").and_then(Value::as_array) {
            for c in dc {
                match (c.get("textDocument"), c.get("edits")) {
                    (Some(td), Some(e)) => {
                        if let Some(uri) = s(td, "uri") {
                            w.push(uri, parse_text_edits(e));
                        }
                    }
                    _ => w.skipped += 1,
                }
            }
        } else if let Some(ch) = v.get("changes").and_then(Value::as_object) {
            for (uri, e) in ch {
                w.push(uri.clone(), parse_text_edits(e));
            }
        }
        w
    }

    fn push(&mut self, uri: String, edits: Vec<TextEdit>) {
        match self.changes.iter_mut().find(|(u, _)| *u == uri) {
            Some((_, e)) => e.extend(edits),
            None => self.changes.push((uri, edits)),
        }
    }

    pub fn edit_count(&self) -> usize {
        self.changes.iter().map(|c| c.1.len()).sum()
    }
}

// ----------------------------------------------------------------------
// Completion
// ----------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct CompletionItem {
    pub label: String,
    pub kind: u32,
    pub detail: Option<String>,
    pub documentation: Option<String>,
    pub filter_text: String,
    pub sort_text: String,
    /// Text to insert (a snippet when `is_snippet`).
    pub insert_text: String,
    pub is_snippet: bool,
    /// Range the insertion replaces (`textEdit`); else the word before
    /// the caret.
    pub edit_range: Option<LspRange>,
    pub additional_edits: Vec<TextEdit>,
    pub preselect: bool,
}

impl CompletionItem {
    pub fn parse(v: &Value, defaults: Option<&Value>) -> Option<CompletionItem> {
        let label = s(v, "label")?;
        let fmt = v
            .get("insertTextFormat")
            .or_else(|| defaults.and_then(|d| d.get("insertTextFormat")))
            .and_then(Value::as_u64)
            .unwrap_or(1);
        let (text, edit_range) = match v.get("textEdit") {
            Some(te) => (
                s(te, "newText").unwrap_or_else(|| label.clone()),
                range(te, "range").or_else(|| range(te, "insert")),
            ),
            None => {
                let dr = defaults
                    .and_then(|d| d.get("editRange"))
                    .and_then(|r| LspRange::from_json(r).or_else(|| range(r, "insert")));
                (
                    s(v, "textEditText")
                        .or_else(|| s(v, "insertText"))
                        .unwrap_or_else(|| label.clone()),
                    dr,
                )
            }
        };
        Some(CompletionItem {
            kind: v.get("kind").and_then(Value::as_u64).unwrap_or(0) as u32,
            detail: s(v, "detail").filter(|d| !d.is_empty()),
            documentation: v
                .get("documentation")
                .map(markup_text)
                .filter(|d| !d.is_empty()),
            filter_text: s(v, "filterText").unwrap_or_else(|| label.clone()),
            sort_text: s(v, "sortText").unwrap_or_else(|| label.clone()),
            insert_text: text,
            is_snippet: fmt == 2,
            edit_range,
            additional_edits: v
                .get("additionalTextEdits")
                .map(parse_text_edits)
                .unwrap_or_default(),
            preselect: v.get("preselect").and_then(Value::as_bool).unwrap_or(false),
            label,
        })
    }
}

/// `CompletionItem[]` or `CompletionList`: the items and `isIncomplete`.
pub fn parse_completion(v: &Value) -> (Vec<CompletionItem>, bool) {
    match v {
        Value::Array(a) => (
            a.iter()
                .filter_map(|i| CompletionItem::parse(i, None))
                .collect(),
            false,
        ),
        Value::Object(o) => {
            let defaults = o.get("itemDefaults");
            let items = o
                .get("items")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|i| CompletionItem::parse(i, defaults))
                        .collect()
                })
                .unwrap_or_default();
            let inc = o
                .get("isIncomplete")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            (items, inc)
        }
        _ => (Vec::new(), false),
    }
}

// ----------------------------------------------------------------------
// Signature help
// ----------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Signature {
    pub label: String,
    pub documentation: Option<String>,
    /// Byte ranges of the parameters inside `label`.
    pub params: Vec<std::ops::Range<usize>>,
    pub active_param: Option<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SignatureHelp {
    pub signatures: Vec<Signature>,
    pub active: usize,
}

pub fn parse_signature_help(v: &Value) -> Option<SignatureHelp> {
    let sigs = v.get("signatures")?.as_array()?;
    if sigs.is_empty() {
        return None;
    }
    let top_param = v.get("activeParameter").and_then(Value::as_u64);
    let signatures = sigs
        .iter()
        .filter_map(|sv| {
            let label = s(sv, "label")?;
            let params = sv
                .get("parameters")
                .and_then(Value::as_array)
                .map(|ps| {
                    let mut from = 0;
                    ps.iter()
                        .filter_map(|p| {
                            let l = p.get("label")?;
                            let r = if let Some(a) = l.as_array() {
                                // [start, end] in UTF-16 units of the label.
                                let a0 = a.first()?.as_u64()? as u32;
                                let a1 = a.get(1)?.as_u64()? as u32;
                                let b0 = crate::position::byte_of_units(
                                    &label,
                                    a0,
                                    crate::position::PositionEncoding::Utf16,
                                );
                                let b1 = crate::position::byte_of_units(
                                    &label,
                                    a1,
                                    crate::position::PositionEncoding::Utf16,
                                );
                                b0..b1
                            } else {
                                let t = l.as_str()?;
                                let i = label[from..].find(t)? + from;
                                i..i + t.len()
                            };
                            from = r.end;
                            Some(r)
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(Signature {
                documentation: sv
                    .get("documentation")
                    .map(markup_text)
                    .filter(|d| !d.is_empty()),
                active_param: sv
                    .get("activeParameter")
                    .and_then(Value::as_u64)
                    .or(top_param)
                    .map(|n| n as usize),
                params,
                label,
            })
        })
        .collect::<Vec<_>>();
    if signatures.is_empty() {
        return None;
    }
    let active = v
        .get("activeSignature")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    Some(SignatureHelp {
        active: active.min(signatures.len() - 1),
        signatures,
    })
}

// ----------------------------------------------------------------------
// Code actions
// ----------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct CodeAction {
    pub title: String,
    pub kind: Option<String>,
    pub edit: Option<WorkspaceEdit>,
    /// A `Command` to run with `workspace/executeCommand`.
    pub command: Option<Value>,
    pub preferred: bool,
    pub disabled: Option<String>,
}

pub fn parse_code_actions(v: &Value) -> Vec<CodeAction> {
    let Some(a) = v.as_array() else {
        return Vec::new();
    };
    a.iter()
        .filter_map(|it| {
            let title = s(it, "title")?;
            // A bare Command has a string "command".
            if it.get("command").is_some_and(Value::is_string) {
                return Some(CodeAction {
                    title,
                    kind: None,
                    edit: None,
                    command: Some(it.clone()),
                    preferred: false,
                    disabled: None,
                });
            }
            Some(CodeAction {
                title,
                kind: s(it, "kind"),
                edit: it.get("edit").map(WorkspaceEdit::parse),
                command: it.get("command").cloned().filter(|c| !c.is_null()),
                preferred: it
                    .get("isPreferred")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                disabled: it.get("disabled").and_then(|d| s(d, "reason")),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hover_markup_forms() {
        assert_eq!(
            markup_text(&json!({"kind": "markdown", "value": "**x**"})),
            "**x**"
        );
        assert_eq!(
            markup_text(&json!([{"language": "rust", "value": "fn f()"}, "doc"])),
            "```rust\nfn f()\n```\n\ndoc"
        );
    }

    #[test]
    fn locations_and_links() {
        let r = json!({"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 5}});
        let l = parse_locations(&json!({"uri": "file:///a", "range": r}));
        assert_eq!(l.len(), 1);
        let l = parse_locations(
            &json!([{"targetUri": "file:///b", "targetRange": r, "targetSelectionRange": r}]),
        );
        assert_eq!(l[0].uri, "file:///b");
        assert!(parse_locations(&Value::Null).is_empty());
    }

    #[test]
    fn nested_symbols_are_flattened() {
        let r = json!({"start": {"line": 0, "character": 0}, "end": {"line": 9, "character": 1}});
        let v = json!([{"name": "S", "kind": 23, "range": r, "selectionRange": r,
            "children": [{"name": "f", "kind": 6, "range": r, "selectionRange": r, "detail": "fn()"}]}]);
        let s = parse_symbols(&v);
        assert_eq!(s.len(), 2);
        assert_eq!((s[1].depth, s[1].container.as_deref()), (1, Some("S")));
        assert_eq!(symbol_kind_name(s[0].kind), "estructura");
    }

    #[test]
    fn completion_list_with_defaults_and_snippets() {
        let r = json!({"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}});
        let v = json!({"isIncomplete": true, "itemDefaults": {"insertTextFormat": 2, "editRange": r},
            "items": [{"label": "println!", "insertText": "println!(\"$1\")", "kind": 3},
                      {"label": "x", "insertTextFormat": 1}]});
        let (items, inc) = parse_completion(&v);
        assert!(inc);
        assert!(items[0].is_snippet);
        assert!(items[0].edit_range.is_some());
        assert!(!items[1].is_snippet);
        assert_eq!(items[1].insert_text, "x");
    }

    #[test]
    fn signature_parameters_by_label_or_offsets() {
        let v = json!({"signatures": [{"label": "f(a: i32, ñ: &str)",
            "parameters": [{"label": "a: i32"}, {"label": [10, 17]}]}], "activeParameter": 1});
        let h = parse_signature_help(&v).unwrap();
        let sig = &h.signatures[0];
        assert_eq!(&sig.label[sig.params[0].clone()], "a: i32");
        assert_eq!(&sig.label[sig.params[1].clone()], "ñ: &str");
        assert_eq!(sig.active_param, Some(1));
    }

    #[test]
    fn workspace_edits_both_forms() {
        let r = json!({"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}});
        let w = WorkspaceEdit::parse(
            &json!({"changes": {"file:///a": [{"range": r, "newText": "x"}]}}),
        );
        assert_eq!(w.edit_count(), 1);
        let w = WorkspaceEdit::parse(&json!({"documentChanges": [
            {"textDocument": {"uri": "file:///a", "version": 1}, "edits": [{"range": r, "newText": "y"}]},
            {"kind": "create", "uri": "file:///n"}]}));
        assert_eq!((w.edit_count(), w.skipped), (1, 1));
        let acts = parse_code_actions(
            &json!([{"title": "Fix", "kind": "quickfix", "edit": {"changes": {}}},
            {"title": "Cmd", "command": "do.it", "arguments": []}]),
        );
        assert_eq!(acts.len(), 2);
        assert!(acts[1].command.is_some());
    }
}
