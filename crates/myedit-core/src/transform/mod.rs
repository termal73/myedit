//! UI-independent text transformations (Convertir / Editar / Ordenar).
//!
//! Every transformation is a pure function over a `&str` (a selection, a
//! line range or the whole text) returning the replacement. Terminators are
//! preserved: per-line operations keep each line's own `\n` / `\r\n`, and
//! operations that reorder lines use the first terminator found in the text
//! (or [`Ctx::eol`] when it has none) and keep whether the text ended with a
//! terminator.
//!
//! For huge documents [`apply`] switches to a streaming path (line by line
//! with bounded memory, or an external merge sort with temp files), builds
//! the result as a replacement plan and installs it as one undo step; see
//! [`Document::snapshot`](crate::Document::snapshot) and
//! [`Snapshot::plan_map_lines`](crate::Snapshot::plan_map_lines).

pub mod apply;
pub mod case;
pub mod commands;
pub mod comment;
pub mod dups;
pub mod encode;
pub mod extsort;
pub mod lines;
pub mod sort;
pub mod space;

pub use apply::{
    apply, invalid_line_edits, invalid_note, invalid_refusal, lines_range, plan_document,
    plan_range, refuses_invalid, snap_boundary, Outcome, INLINE_LIMIT,
};
pub use commands::{transform_commands, Kind, NoSelection, Stream, TransformCommand, TransformFn};
pub use dups::{DupFinder, DupOptions, LineBits, TwoPass};
pub use sort::{ColumnSpec, Field, KeyDef, SortKey, SortSpec};

use std::fmt;

/// Why a transformation could not be applied (message is Spanish, ready to
/// show to the user).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransformError(pub String);

impl TransformError {
    pub fn new(msg: impl Into<String>) -> TransformError {
        TransformError(msg.into())
    }
}

impl fmt::Display for TransformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TransformError {}

impl From<crate::EditError> for TransformError {
    fn from(e: crate::EditError) -> Self {
        TransformError(match e {
            crate::EditError::NotReady => "El documento aún se está cargando".into(),
            crate::EditError::Stale => "El documento ha cambiado durante la operación".into(),
            crate::EditError::OutsideEditable => {
                "Solo se puede editar la zona estrechada (Ver › Ampliar para ver todo)".into()
            }
            other => format!("No se puede editar: {other}"),
        })
    }
}

impl From<std::io::Error> for TransformError {
    fn from(e: std::io::Error) -> Self {
        TransformError(format!("Error de E/S: {e}"))
    }
}

/// Parameters shared by the transformations.
#[derive(Clone, Debug)]
pub struct Ctx {
    /// Terminator used when the text has none to copy (`"\n"` or `"\r\n"`).
    pub eol: &'static str,
    /// Width of a tab stop (tabify / untabify / outdent).
    pub tab_width: usize,
    /// Indent with a tab (true) or with `tab_width` spaces.
    pub indent_with_tabs: bool,
    /// Line-comment prefix for comment / uncomment.
    pub comment_prefix: String,
    /// Separator inserted by "join lines".
    pub join_sep: String,
    /// Delimiter used by "split lines".
    pub split_delim: String,
    /// Maximum width of "wrap lines".
    pub wrap_width: usize,
    /// Column delimiter for "sort by column" (e.g. `","`, `"\t"`).
    pub sort_delim: String,
    /// 1-based column for "sort by column".
    pub sort_column: usize,
    /// Seed of the random shuffle; 0 picks one from the clock.
    pub shuffle_seed: u64,
    /// 1-based word of "sort by word" (the app sets the caret's word).
    pub sort_word: usize,
    /// Reference line of "sort by similarity" (the app sets the caret
    /// line).
    pub sort_reference: String,
    /// The multi-key sort of "Ordenación avanzada" (`None`: code point).
    pub sort_spec: Option<std::sync::Arc<SortSpec>>,
    /// Options of "quitar duplicadas (opciones avanzadas)".
    pub dups: DupOptions,
}

impl Default for Ctx {
    fn default() -> Ctx {
        Ctx {
            eol: "\n",
            tab_width: 4,
            indent_with_tabs: true,
            comment_prefix: "//".into(),
            join_sep: " ".into(),
            split_delim: ",".into(),
            wrap_width: 80,
            sort_delim: ",".into(),
            sort_column: 1,
            shuffle_seed: 0,
            sort_word: 1,
            sort_reference: String::new(),
            sort_spec: None,
            dups: DupOptions::default(),
        }
    }
}

impl Ctx {
    /// A context whose comment prefix follows the file extension (without
    /// the dot, any case).
    pub fn for_extension(ext: &str) -> Ctx {
        Ctx {
            comment_prefix: comment::prefix_for_extension(ext).into(),
            ..Ctx::default()
        }
    }

    /// One indentation step.
    pub fn indent_unit(&self) -> String {
        if self.indent_with_tabs {
            "\t".into()
        } else {
            " ".repeat(self.tab_width.max(1))
        }
    }
}

/// Splits `text` into `(body, terminator)` pairs; the last pair has an empty
/// terminator when the text does not end with one. `""` gives no pairs.
pub fn split_keep(text: &str) -> impl Iterator<Item = (&str, &str)> {
    text.split_inclusive('\n').map(|l| {
        if let Some(b) = l.strip_suffix("\r\n") {
            (b, "\r\n")
        } else if let Some(b) = l.strip_suffix('\n') {
            (b, "\n")
        } else {
            (l, "")
        }
    })
}

/// Applies `f` to the body of every line, keeping each line's terminator.
pub fn map_lines(text: &str, mut f: impl FnMut(&str) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    for (body, eol) in split_keep(text) {
        out.push_str(&f(body));
        out.push_str(eol);
    }
    out
}

/// A text split into line bodies plus the terminator to rejoin them with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lines<'a> {
    pub bodies: Vec<&'a str>,
    /// The first terminator found, else the default given to [`Lines::parse`].
    pub eol: &'a str,
    /// Whether the last line was terminated.
    pub final_eol: bool,
}

impl<'a> Lines<'a> {
    pub fn parse(text: &'a str, default_eol: &'a str) -> Lines<'a> {
        let mut eol = None;
        let mut final_eol = false;
        let mut bodies = Vec::new();
        for (b, e) in split_keep(text) {
            if eol.is_none() && !e.is_empty() {
                eol = Some(e);
            }
            final_eol = !e.is_empty();
            bodies.push(b);
        }
        Lines {
            bodies,
            eol: eol.unwrap_or(default_eol),
            final_eol,
        }
    }

    /// Rejoins `bodies` (not necessarily this struct's) with the terminator;
    /// the result ends with one iff the original text did (and it is not
    /// empty).
    pub fn render<S: AsRef<str>>(&self, bodies: &[S]) -> String {
        let mut out = String::new();
        for (i, b) in bodies.iter().enumerate() {
            if i > 0 {
                out.push_str(self.eol);
            }
            out.push_str(b.as_ref());
        }
        if self.final_eol && !bodies.is_empty() {
            out.push_str(self.eol);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_render_roundtrip() {
        for t in [
            "",
            "a",
            "a\n",
            "a\r\nb",
            "a\r\nb\r\n",
            "\n",
            "\n\n",
            "x\n\ny",
        ] {
            let l = Lines::parse(t, "\n");
            let again = l.render(&l.bodies);
            assert_eq!(again, t, "{t:?}");
        }
    }

    #[test]
    fn eol_detection_uses_first() {
        let l = Lines::parse("a\r\nb\nc", "\n");
        assert_eq!(l.eol, "\r\n");
        assert!(!l.final_eol);
        assert_eq!(Lines::parse("abc", "\r\n").eol, "\r\n");
    }

    #[test]
    fn map_lines_keeps_each_terminator() {
        let r = map_lines("a\r\nb\nc", |l| l.to_uppercase());
        assert_eq!(r, "A\r\nB\nC");
    }
}
