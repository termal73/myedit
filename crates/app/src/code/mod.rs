//! Code intelligence in the editor: language servers (diagnostics, hover,
//! go to definition, references, symbols, rename, formatting, completion,
//! signature help, code actions), the ctags fallback, Tag Jump, word
//! completion and snippets.
//!
//! This module holds the state and the UI pieces; the glue with the tabs
//! and the command registry is `code_commands.rs` (a child of `app`). The
//! editor only exposes small hooks (`editor/code_edit.rs`).
//!
//! # Outline API
//!
//! [`CodeIntel::outline`] gives the symbols of a tab (from the language
//! server's document symbols, or ctags on the saved file) with document
//! offsets and nesting depth, for an "Esquema" panel to show.

pub mod completion;
pub mod lsp;
pub mod panels;
pub mod popups;
pub mod snippets;
pub mod snippets_ui;
pub mod tags;

use std::collections::HashMap;
use std::ops::Range;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::Instant;

use myedit_core::Document;
use serde::{Deserialize, Serialize};

/// Code intelligence settings (`settings.json` → `"codigo"`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CodeSettings {
    /// Start language servers found on PATH.
    pub servidores_lenguaje: bool,
    /// Documents above this size (MB) are never sent to a server.
    pub limite_mb: u64,
    /// Server entries (VS Code style): `{"name", "languages", "command",
    /// "args", "init_options", "settings", "root_markers", "env",
    /// "enabled"}`. An entry named like a built-in one changes it.
    pub servidores: Vec<serde_json::Value>,
    /// Completion popup while typing (with a server).
    pub autocompletar: bool,
    /// Hover information when the mouse rests on a symbol.
    pub info_al_pasar: bool,
    /// Tab after a snippet prefix inserts the snippet.
    pub tab_fragmentos: bool,
    /// Word completion includes the words of the open documents.
    pub palabras: bool,
}

impl Default for CodeSettings {
    fn default() -> Self {
        CodeSettings {
            servidores_lenguaje: true,
            limite_mb: 16,
            servidores: Vec::new(),
            autocompletar: true,
            info_al_pasar: true,
            tab_fragmentos: true,
            palabras: true,
        }
    }
}

impl CodeSettings {
    pub fn lsp_settings(&self) -> lsp::LspSettings {
        lsp::LspSettings {
            enabled: self.servidores_lenguaje,
            max_bytes: self.limite_mb.clamp(1, 4096) << 20,
            servers: myedit_lsp::config::merge_servers(&self.servidores),
        }
    }
}

/// One symbol of a document, for an outline view.
#[derive(Clone, Debug, PartialEq)]
pub struct OutlineSymbol {
    pub name: String,
    /// Spanish kind name ("función", "estructura"...).
    pub kind: &'static str,
    pub detail: Option<String>,
    /// Nesting level (0 = top).
    pub depth: u32,
    /// Whole symbol, in document bytes.
    pub range: Range<u64>,
    /// The name (where to put the caret).
    pub selection: Range<u64>,
}

/// Symbols of one tab and the document version they belong to.
#[derive(Clone, Debug, Default)]
pub struct Outline {
    pub version: u64,
    pub symbols: Vec<OutlineSymbol>,
    /// Built from ctags (line granularity) rather than a language server.
    pub from_ctags: bool,
}

/// A running word-index job: tab, document version, result.
type IndexJob = (u64, u64, Receiver<HashMap<String, u32>>);

/// Word index of the open documents, rebuilt in the background.
#[derive(Default)]
pub struct WordIndex {
    per_tab: HashMap<u64, (u64, Arc<HashMap<String, u32>>)>,
    job: Option<IndexJob>,
}

impl WordIndex {
    /// Starts indexing one tab whose index is outdated (one job at a time).
    pub fn update(&mut self, tab: u64, doc: &Document) {
        if let Some((t, v, rx)) = &self.job {
            if let Ok(m) = rx.try_recv() {
                self.per_tab.insert(*t, (*v, Arc::new(m)));
                self.job = None;
            } else {
                return;
            }
        }
        if !matches!(doc.load_state(), myedit_core::LoadState::Ready) {
            return;
        }
        if self.per_tab.get(&tab).is_some_and(|x| x.0 == doc.version()) {
            return;
        }
        let end = doc
            .byte_len()
            .min(myedit_lsp::words::INDEX_BYTES_PER_DOC as u64);
        let text = doc.text(0..end).into_owned();
        let (tx, rx) = mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("myedit-words".into())
            .spawn(move || {
                let _ = tx.send(myedit_lsp::words::index(&text));
            });
        self.job = Some((tab, doc.version(), rx));
    }

    pub fn retain(&mut self, live: &[u64]) {
        self.per_tab.retain(|k, _| live.contains(k));
    }

    pub fn indexes(&self) -> Vec<Arc<HashMap<String, u32>>> {
        self.per_tab.values().map(|v| v.1.clone()).collect()
    }
}

/// Text around `caret` used for word completion (about 64 KB each side,
/// on character boundaries) and the caret's offset in it.
pub fn neighbourhood(doc: &Document, caret: u64) -> (String, usize) {
    const SIDE: u64 = 64 << 10;
    let mut a = caret.saturating_sub(SIDE);
    while a > 0 && !doc.is_char_boundary(a) {
        a -= 1;
    }
    let mut b = (caret + SIDE).min(doc.byte_len());
    while b < doc.byte_len() && !doc.is_char_boundary(b) {
        b += 1;
    }
    let t = doc.text(a..b).into_owned();
    (t, (caret - a) as usize)
}

/// LSP language id of a document (by file name).
pub fn language_of(doc: &Document) -> Option<&'static str> {
    doc.path().and_then(myedit_lsp::config::language_for_path)
}

/// Comment markers of common languages (for `$LINE_COMMENT`).
pub fn comment_markers(
    lang: Option<&str>,
) -> (Option<&'static str>, Option<(&'static str, &'static str)>) {
    match lang {
        Some(
            "rust" | "c" | "cpp" | "go" | "javascript" | "typescript" | "javascriptreact"
            | "typescriptreact" | "java" | "csharp" | "jsonc" | "scss" | "less" | "php",
        ) => (Some("//"), Some(("/*", "*/"))),
        Some("css") => (None, Some(("/*", "*/"))),
        Some("python" | "shellscript" | "powershell" | "ruby" | "yaml" | "toml" | "cmake") => {
            (Some("#"), None)
        }
        Some("sql" | "lua") => (Some("--"), None),
        Some("html" | "xml" | "markdown") => (None, Some(("<!--", "-->"))),
        Some("bat") => (Some("REM"), None),
        _ => (None, None),
    }
}

/// Everything code intelligence keeps between frames.
pub struct CodeIntel {
    pub settings: CodeSettings,
    pub lsp: lsp::Lsp,
    pub tags: tags::Tags,
    pub words: WordIndex,
    pub snippets: snippets_ui::Library,
    pub snippets_window: snippets_ui::SnippetsWindow,
    pub session: Option<snippets::Session>,
    pub completion: Option<completion::Popup>,
    /// Word start where the user closed the popup (no auto popup again).
    pub dismissed: Option<(u64, u64)>,
    pub hover: Option<popups::Hover>,
    pub hover_track: popups::HoverTracker,
    pub signature: Option<popups::Signature>,
    pub actions: Option<popups::Actions>,
    pub picker: Option<panels::Picker>,
    pub rename: Option<panels::Rename>,
    pub problems_open: bool,
    pub problems_sel: usize,
    pub locations: Option<panels::Locations>,
    pub servers_open: bool,
    pub outlines: HashMap<u64, Outline>,
    /// When the active document last changed (outline refresh delay).
    pub changed_at: Option<(u64, u64, Instant)>,
    /// Decorations installed in each tab's editor: (diag gen, version,
    /// session shown).
    pub deco_state: HashMap<u64, (u64, u64, bool)>,
    /// Jump waiting for a document to finish loading.
    pub pending_jump: Option<(u64, panels::Target)>,
    /// Workspace edits waiting for documents to load: (path, edits, enc).
    pub pending_edits: Vec<(
        std::path::PathBuf,
        Vec<myedit_lsp::types::TextEdit>,
        myedit_lsp::PositionEncoding,
    )>,
}

impl CodeIntel {
    pub fn new(settings: CodeSettings) -> CodeIntel {
        CodeIntel {
            lsp: lsp::Lsp::new(settings.lsp_settings()),
            settings,
            tags: tags::Tags::default(),
            words: WordIndex::default(),
            snippets: snippets_ui::Library::default(),
            snippets_window: snippets_ui::SnippetsWindow::default(),
            session: None,
            completion: None,
            dismissed: None,
            hover: None,
            hover_track: popups::HoverTracker::default(),
            signature: None,
            actions: None,
            picker: None,
            rename: None,
            problems_open: false,
            problems_sel: 0,
            locations: None,
            servers_open: false,
            outlines: HashMap::new(),
            changed_at: None,
            deco_state: HashMap::new(),
            pending_jump: None,
            pending_edits: Vec::new(),
        }
    }

    /// Symbols of tab `tab` for an outline view, if known. The offsets
    /// belong to document version `Outline::version` (refreshed shortly
    /// after edits).
    pub fn outline(&self, tab: u64) -> Option<&Outline> {
        self.outlines.get(&tab)
    }

    /// Applies changed settings (servers restart when their list changed).
    pub fn apply_settings(&mut self, s: CodeSettings) {
        let restart = s.servidores != self.settings.servidores
            || s.servidores_lenguaje != self.settings.servidores_lenguaje;
        self.lsp.settings = s.lsp_settings();
        self.settings = s;
        if restart {
            self.lsp.restart_all();
        }
    }

    /// A popup or picker that owns the keyboard is open.
    pub fn modal_open(&self) -> bool {
        self.picker.is_some() || self.rename.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_defaults_and_servers() {
        let s: CodeSettings = serde_json::from_str(
            r#"{"limite_mb": 8, "servidores": [{"name": "clangd", "args": ["--log=error"]}]}"#,
        )
        .unwrap();
        assert!(s.servidores_lenguaje && s.tab_fragmentos);
        let l = s.lsp_settings();
        assert_eq!(l.max_bytes, 8 << 20);
        let c = l.servers.iter().find(|x| x.name == "clangd").unwrap();
        assert_eq!(c.args, ["--log=error"]);
    }

    #[test]
    fn neighbourhood_is_bounded_and_on_boundaries() {
        let mut d = Document::from_text(&"ñ".repeat(100_000));
        while !matches!(d.load_state(), myedit_core::LoadState::Ready) {
            d.poll();
        }
        let (t, c) = neighbourhood(&d, 100_001 - 1);
        assert!(t.len() <= (128 << 10) + 4);
        assert!(t.is_char_boundary(c));
    }
}
