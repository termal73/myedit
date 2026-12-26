//! The catalogue of transformation commands ([`transform_commands`]): id,
//! Spanish name, suggested shortcut, category and the function to run, ready
//! to be registered in a command registry.

use super::case::{self, Style};
use super::dups::{self, DupDelete, TwoPass};
use super::sort::{self, Field, SortKey, SortSpec};
use super::{comment, encode, lines, map_lines, space};
use super::{Ctx, TransformError};
use crate::LineEdit;

/// Runs a transformation over a text slice and returns the replacement.
pub type TransformFn = fn(&str, &Ctx) -> Result<String, TransformError>;

/// What the command works on when there is no selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoSelection {
    /// The line with the caret (terminator included).
    Line,
    /// The whole document.
    Document,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Replace the target text by `run(text)`.
    Text,
    /// Swap the selected lines with the previous one (`run` rotates the
    /// `[previous][block]` region).
    MoveUp,
    /// Swap the selected lines with the next one (`run` rotates the
    /// `[block][next]` region).
    MoveDown,
}

/// A stateful per-line rewriter (see [`Stream::Stateful`]).
pub type LineRewriter = Box<dyn FnMut(&str) -> LineEdit>;

/// How a command is done on a document too large to hold as one string.
#[derive(Clone, Copy)]
pub enum Stream {
    /// Not available for huge documents.
    None,
    /// Stateless per-line rewrite.
    Line(fn(&str, &Ctx) -> LineEdit),
    /// Per-line rewrite with state (creates the rewriter).
    Stateful(fn(&Ctx) -> LineRewriter),
    /// External merge sort / shuffle.
    Sort(fn(&Ctx) -> SortSpec),
    /// Two passes over the lines: one to observe, one to rewrite.
    TwoPass(fn(&Ctx) -> Box<dyn TwoPass>),
}

#[derive(Clone)]
pub struct TransformCommand {
    /// Stable id such as `"convert.upper"`.
    pub id: &'static str,
    /// Spanish menu name.
    pub name: &'static str,
    /// Suggested default shortcut (e.g. `"Ctrl+Shift+D"`).
    pub shortcut: Option<&'static str>,
    /// `"Convertir"`, `"Editar"` or `"Ordenar"`.
    pub category: &'static str,
    /// The pure transformation.
    pub run: TransformFn,
    /// Expand a partial selection to whole lines before running.
    pub linewise: bool,
    pub no_selection: NoSelection,
    pub kind: Kind,
    pub stream: Stream,
}

/// `Replace` only when the line actually changes.
pub fn changed(old: &str, new: String) -> LineEdit {
    if old == new {
        LineEdit::Keep
    } else {
        LineEdit::Replace(new)
    }
}

fn base(
    id: &'static str,
    name: &'static str,
    shortcut: Option<&'static str>,
    category: &'static str,
    run: TransformFn,
) -> TransformCommand {
    TransformCommand {
        id,
        name,
        shortcut,
        category,
        run,
        linewise: false,
        no_selection: NoSelection::Line,
        kind: Kind::Text,
        stream: Stream::None,
    }
}

impl TransformCommand {
    fn lines(mut self) -> Self {
        self.linewise = true;
        self
    }
    fn on_document(mut self) -> Self {
        self.no_selection = NoSelection::Document;
        self
    }
    fn kind(mut self, k: Kind) -> Self {
        self.kind = k;
        self
    }
    fn stream(mut self, s: Stream) -> Self {
        self.stream = s;
        self
    }
}

/// A command that is a per-line function `$e` of the line `$l` (and context
/// `$c`): defines both the text version and the streaming one.
macro_rules! per_line {
    ($cmd:expr, |$l:ident, $c:ident| $e:expr) => {{
        let mut cmd = $cmd;
        cmd.run = |t: &str, $c: &Ctx| Ok(map_lines(t, |$l: &str| $e));
        cmd.stream = Stream::Line(|$l: &str, $c: &Ctx| changed($l, $e));
        cmd
    }};
}

fn ok(s: String) -> Result<String, TransformError> {
    Ok(s)
}

fn is_blank(l: &str) -> bool {
    l.trim().is_empty()
}

fn spec_alpha(_: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Alpha)
}
fn spec_alpha_desc(_: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Alpha).descending()
}
fn spec_alpha_ci(_: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Alpha).ignoring_case()
}
fn spec_natural(_: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Natural).ignoring_case()
}
fn spec_numeric(_: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Numeric)
}
fn spec_length(_: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Length)
}
fn spec_column(c: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Alpha).by_column(&c.sort_delim, c.sort_column)
}
fn spec_column_numeric(c: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Numeric).by_column(&c.sort_delim, c.sort_column)
}
fn spec_shuffle(c: &Ctx) -> SortSpec {
    SortSpec::shuffled(c.shuffle_seed)
}
fn spec_unique(_: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Alpha).unique()
}
fn spec_words(_: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Words)
}
fn spec_words_desc(_: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Words).descending()
}
fn spec_word(c: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Natural)
        .ignoring_case()
        .by_field(Field::Word(c.sort_word.max(1)))
}
fn spec_date(_: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Date)
}
fn spec_date_desc(_: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Date).descending()
}
fn spec_frequency(_: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Frequency)
}
fn spec_frequency_desc(_: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Frequency).descending()
}
fn spec_ipv4(_: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Ipv4)
}
fn spec_ipv4_desc(_: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Ipv4).descending()
}
fn spec_ipv6(_: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Ipv6)
}
fn spec_ipv6_desc(_: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Ipv6).descending()
}
fn spec_similarity(c: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Similarity).with_reference(&c.sort_reference)
}
fn spec_group(_: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Group)
}
fn spec_locale(_: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Locale)
}
fn spec_locale_desc(_: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::Locale).descending()
}
fn spec_locale_es(_: &Ctx) -> SortSpec {
    SortSpec::new(SortKey::LocaleEs)
}
fn spec_advanced(c: &Ctx) -> SortSpec {
    c.sort_spec
        .as_deref()
        .cloned()
        .unwrap_or_else(|| SortSpec::new(SortKey::Alpha))
}

/// A sort command whose text version sorts with its own spec.
macro_rules! sort_by {
    ($id:expr, $name:expr, $spec:ident) => {
        sort_cmd($id, $name, $spec, |t, c| {
            ok(sort::sort_lines(t, &$spec(c), c))
        })
    };
}

fn dedupe_last_stream(_: &Ctx) -> Box<dyn TwoPass> {
    Box::new(DupDelete::new(dups::DupOptions {
        keep_last: true,
        ..Default::default()
    }))
}
fn dedupe_options_stream(c: &Ctx) -> Box<dyn TwoPass> {
    Box::new(DupDelete::new(c.dups.clone()))
}

fn sort_cmd(
    id: &'static str,
    name: &'static str,
    spec: fn(&Ctx) -> SortSpec,
    run: TransformFn,
) -> TransformCommand {
    base(id, name, None, "Ordenar", run)
        .lines()
        .on_document()
        .stream(Stream::Sort(spec))
}

fn dedupe_adjacent_stream(_: &Ctx) -> LineRewriter {
    let mut prev: Option<String> = None;
    Box::new(move |l| {
        let dup = prev.as_deref() == Some(l);
        if !dup {
            prev = Some(l.to_string());
        }
        if dup {
            LineEdit::Delete
        } else {
            LineEdit::Keep
        }
    })
}

/// Global de-duplication for huge documents: remembers a 128-bit hash of
/// every distinct line (16 bytes each) instead of the lines themselves.
fn dedupe_global_stream(_: &Ctx) -> LineRewriter {
    use std::collections::HashSet;
    use std::hash::{Hash, Hasher};
    let mut seen: HashSet<(u64, u64)> = HashSet::new();
    Box::new(move |l| {
        let mut a = std::collections::hash_map::DefaultHasher::new();
        l.hash(&mut a);
        let mut b = std::collections::hash_map::DefaultHasher::new();
        0x5bd1_e995u32.hash(&mut b);
        l.hash(&mut b);
        if seen.insert((a.finish(), b.finish())) {
            LineEdit::Keep
        } else {
            LineEdit::Delete
        }
    })
}

fn collapse_blank_stream(_: &Ctx) -> LineRewriter {
    let mut prev_blank = false;
    Box::new(move |l| {
        let blank = is_blank(l);
        let del = blank && prev_blank;
        prev_blank = blank;
        if del {
            LineEdit::Delete
        } else {
            LineEdit::Keep
        }
    })
}

/// All transformation commands, in menu order.
pub fn transform_commands() -> Vec<TransformCommand> {
    let cv = "Convertir";
    let ed = "Editar";
    vec![
        // ---- Convertir: mayúsculas / minúsculas
        per_line!(
            base(
                "convert.upper",
                "MAYÚSCULAS",
                Some("Ctrl+Shift+U"),
                cv,
                |t, _| ok(case::upper(t))
            ),
            |l, _c| case::upper(l)
        ),
        per_line!(
            base(
                "convert.lower",
                "minúsculas",
                Some("Ctrl+U"),
                cv,
                |t, _| ok(case::lower(t))
            ),
            |l, _c| case::lower(l)
        ),
        per_line!(
            base("convert.title", "Tipo Título", None, cv, |t, _| ok(
                case::title(t)
            )),
            |l, _c| case::title(l)
        ),
        per_line!(
            base(
                "convert.invert_case",
                "iNVERTIR mayúsculas",
                None,
                cv,
                |t, _| ok(case::invert(t))
            ),
            |l, _c| case::invert(l)
        ),
        per_line!(
            base("convert.snake", "snake_case", None, cv, |t, _| ok(
                case::convert_identifiers(t, Style::Snake)
            )),
            |l, _c| case::convert_identifiers(l, Style::Snake)
        ),
        per_line!(
            base("convert.camel", "camelCase", None, cv, |t, _| ok(
                case::convert_identifiers(t, Style::Camel)
            )),
            |l, _c| case::convert_identifiers(l, Style::Camel)
        ),
        per_line!(
            base("convert.pascal", "PascalCase", None, cv, |t, _| ok(
                case::convert_identifiers(t, Style::Pascal)
            )),
            |l, _c| case::convert_identifiers(l, Style::Pascal)
        ),
        per_line!(
            base("convert.kebab", "kebab-case", None, cv, |t, _| ok(
                case::convert_identifiers(t, Style::Kebab)
            )),
            |l, _c| case::convert_identifiers(l, Style::Kebab)
        ),
        per_line!(
            base(
                "convert.constant",
                "CONSTANTE_MAYÚSCULAS",
                None,
                cv,
                |t, _| ok(case::convert_identifiers(t, Style::Constant))
            ),
            |l, _c| case::convert_identifiers(l, Style::Constant)
        ),
        // ---- Convertir: codificaciones
        base(
            "convert.base64_encode",
            "Codificar Base64",
            None,
            cv,
            |t, _| ok(encode::base64_encode(t)),
        ),
        base(
            "convert.base64_decode",
            "Decodificar Base64",
            None,
            cv,
            |t, _| encode::base64_decode(t),
        ),
        base(
            "convert.base64url_encode",
            "Codificar Base64 (URL)",
            None,
            cv,
            |t, _| ok(encode::base64_url_encode(t)),
        ),
        base(
            "convert.base64url_decode",
            "Decodificar Base64 (URL)",
            None,
            cv,
            |t, _| encode::base64_decode(t),
        ),
        base(
            "convert.url_encode",
            "Codificar URL (porcentaje)",
            None,
            cv,
            |t, _| ok(encode::url_encode(t)),
        ),
        base(
            "convert.url_decode",
            "Decodificar URL (porcentaje)",
            None,
            cv,
            |t, _| encode::url_decode(t),
        ),
        per_line!(
            base(
                "convert.html_encode",
                "Codificar entidades HTML",
                None,
                cv,
                |t, _| ok(encode::html_encode(t))
            ),
            |l, _c| encode::html_encode(l)
        ),
        per_line!(
            base(
                "convert.html_encode_numeric",
                "Codificar entidades HTML (numéricas)",
                None,
                cv,
                |t, _| ok(encode::html_encode_numeric(t))
            ),
            |l, _c| encode::html_encode_numeric(l)
        ),
        per_line!(
            base(
                "convert.html_decode",
                "Decodificar entidades HTML",
                None,
                cv,
                |t, _| ok(encode::html_decode(t))
            ),
            |l, _c| encode::html_decode(l)
        ),
        base(
            "convert.json_escape",
            "Escapar cadena JSON",
            None,
            cv,
            |t, _| ok(encode::json_escape(t)),
        ),
        base(
            "convert.json_unescape",
            "Desescapar cadena JSON",
            None,
            cv,
            |t, _| encode::json_unescape(t),
        ),
        per_line!(
            base(
                "convert.ucn_encode",
                "Escapar como nombres universales (\\uXXXX)",
                None,
                cv,
                |t, _| ok(encode::ucn_encode(t))
            ),
            |l, _c| encode::ucn_encode(l)
        ),
        // Errors are reported (not per_line!, which cannot fail); huge
        // documents keep a line that is not valid as it is.
        base(
            "convert.ucn_decode",
            "Desescapar nombres universales (\\uXXXX)",
            None,
            cv,
            |t, _| encode::ucn_decode(t),
        )
        .stream(Stream::Line(|l, _| {
            changed(l, encode::ucn_decode(l).unwrap_or_else(|_| l.to_string()))
        })),
        // ---- Convertir: Unicode
        per_line!(
            base(
                "convert.nfc",
                "Normalizar Unicode NFC",
                None,
                cv,
                |t, _| ok(encode::nfc(t))
            ),
            |l, _c| encode::nfc(l)
        ),
        per_line!(
            base(
                "convert.nfd",
                "Normalizar Unicode NFD",
                None,
                cv,
                |t, _| ok(encode::nfd(t))
            ),
            |l, _c| encode::nfd(l)
        ),
        per_line!(
            base(
                "convert.nfkc",
                "Normalizar Unicode NFKC",
                None,
                cv,
                |t, _| ok(encode::nfkc(t))
            ),
            |l, _c| encode::nfkc(l)
        ),
        per_line!(
            base(
                "convert.nfkd",
                "Normalizar Unicode NFKD",
                None,
                cv,
                |t, _| ok(encode::nfkd(t))
            ),
            |l, _c| encode::nfkd(l)
        ),
        per_line!(
            base(
                "convert.fullwidth",
                "A ancho completo",
                None,
                cv,
                |t, _| ok(encode::to_fullwidth(t))
            ),
            |l, _c| encode::to_fullwidth(l)
        ),
        per_line!(
            base("convert.halfwidth", "A ancho medio", None, cv, |t, _| ok(
                encode::to_halfwidth(t)
            )),
            |l, _c| encode::to_halfwidth(l)
        ),
        // ---- Convertir: tabuladores
        per_line!(
            base(
                "convert.tabify",
                "Espacios a tabuladores (sangría)",
                None,
                cv,
                |t, c| ok(space::tabify(t, c.tab_width))
            )
            .lines()
            .on_document(),
            |l, c| space::tabify_line(l, c.tab_width)
        ),
        per_line!(
            base(
                "convert.untabify",
                "Tabuladores a espacios",
                None,
                cv,
                |t, c| ok(space::untabify(t, c.tab_width))
            )
            .lines()
            .on_document(),
            |l, c| space::untabify_line(l, c.tab_width)
        ),
        // ---- Editar: líneas
        base(
            "edit.duplicate_line",
            "Duplicar línea",
            Some("Ctrl+Shift+D"),
            ed,
            |t, c| ok(lines::duplicate_lines(t, c)),
        )
        .lines(),
        base(
            "edit.duplicate_selection",
            "Duplicar selección",
            None,
            ed,
            |t, _| ok(lines::duplicate_selection(t)),
        ),
        base(
            "edit.delete_line",
            "Eliminar línea",
            Some("Ctrl+Shift+K"),
            ed,
            |_, _| ok(String::new()),
        )
        .lines(),
        base(
            "edit.move_line_up",
            "Mover línea arriba",
            Some("Alt+Up"),
            ed,
            |t, c| ok(lines::move_first_to_end(t, c)),
        )
        .lines()
        .kind(Kind::MoveUp),
        base(
            "edit.move_line_down",
            "Mover línea abajo",
            Some("Alt+Down"),
            ed,
            |t, c| ok(lines::move_last_to_front(t, c)),
        )
        .lines()
        .kind(Kind::MoveDown),
        base(
            "edit.insert_line_above",
            "Insertar línea vacía arriba",
            Some("Ctrl+Shift+Enter"),
            ed,
            |t, c| ok(lines::insert_line_above(t, c)),
        )
        .lines(),
        base(
            "edit.insert_line_below",
            "Insertar línea vacía debajo",
            Some("Ctrl+Enter"),
            ed,
            |t, c| ok(lines::insert_line_below(t, c)),
        )
        .lines(),
        base(
            "edit.join_lines",
            "Unir líneas",
            Some("Ctrl+J"),
            ed,
            |t, c| ok(lines::join_lines(t, c)),
        )
        .lines(),
        base(
            "edit.split_lines",
            "Dividir líneas por delimitador",
            None,
            ed,
            |t, c| ok(lines::split_lines(t, c)),
        )
        .lines()
        .on_document(),
        base(
            "edit.wrap_lines",
            "Ajustar líneas al ancho",
            None,
            ed,
            |t, c| ok(lines::wrap_lines(t, c)),
        )
        .lines()
        .on_document(),
        base(
            "edit.reverse_lines",
            "Invertir orden de las líneas",
            None,
            ed,
            |t, c| ok(lines::reverse_lines(t, c)),
        )
        .lines()
        .on_document(),
        per_line!(
            base(
                "edit.reverse_each_line",
                "Invertir caracteres de cada línea",
                None,
                ed,
                |t, _| ok(lines::reverse_each_line(t))
            )
            .lines()
            .on_document(),
            |l, _c| l.chars().rev().collect::<String>()
        ),
        // ---- Editar: espacios en blanco
        per_line!(
            base(
                "edit.trim_trailing",
                "Quitar espacios al final",
                None,
                ed,
                |t, _| ok(space::trim_trailing(t))
            )
            .lines()
            .on_document(),
            |l, _c| space::trim_end_line(l)
        ),
        per_line!(
            base(
                "edit.trim_leading",
                "Quitar espacios al principio",
                None,
                ed,
                |t, _| ok(space::trim_leading(t))
            )
            .lines()
            .on_document(),
            |l, _c| space::trim_start_line(l)
        ),
        per_line!(
            base(
                "edit.trim_both",
                "Quitar espacios a ambos lados",
                None,
                ed,
                |t, _| ok(space::trim_both(t))
            )
            .lines()
            .on_document(),
            |l, _c| space::trim_both_line(l)
        ),
        {
            let mut c = base(
                "edit.remove_empty_lines",
                "Eliminar líneas vacías",
                None,
                ed,
                |t, c| ok(space::remove_empty_lines(t, c)),
            )
            .lines()
            .on_document();
            c.stream = Stream::Line(|l, _| {
                if is_blank(l) {
                    LineEdit::Delete
                } else {
                    LineEdit::Keep
                }
            });
            c
        },
        base(
            "edit.collapse_blank_lines",
            "Contraer líneas vacías consecutivas",
            None,
            ed,
            |t, c| ok(space::collapse_blank_lines(t, c)),
        )
        .lines()
        .on_document()
        .stream(Stream::Stateful(collapse_blank_stream)),
        // ---- Editar: sangría y comentarios
        per_line!(
            base("edit.indent", "Aumentar sangría", None, ed, |t, c| ok(
                space::indent(t, c)
            ))
            .lines(),
            |l, c| space::indent_line(l, c)
        ),
        per_line!(
            base("edit.outdent", "Reducir sangría", None, ed, |t, c| ok(
                space::outdent(t, c)
            ))
            .lines(),
            |l, c| space::outdent_line(l, c)
        ),
        base(
            "edit.toggle_comment",
            "Alternar comentario de línea",
            Some("Ctrl+/"),
            ed,
            |t, c| ok(comment::toggle_comment(t, c)),
        )
        .lines(),
        base("edit.comment", "Comentar líneas", None, ed, |t, c| {
            ok(comment::comment_lines(t, c))
        })
        .lines(),
        base("edit.uncomment", "Descomentar líneas", None, ed, |t, c| {
            ok(comment::uncomment_lines(t, c))
        })
        .lines(),
        // ---- Ordenar
        sort_cmd(
            "sort.asc",
            "Ordenar líneas ascendente",
            spec_alpha,
            |t, c| ok(sort::sort_lines(t, &spec_alpha(c), c)),
        ),
        sort_cmd(
            "sort.desc",
            "Ordenar líneas descendente",
            spec_alpha_desc,
            |t, c| ok(sort::sort_lines(t, &spec_alpha_desc(c), c)),
        ),
        sort_cmd(
            "sort.ignore_case",
            "Ordenar sin distinguir mayúsculas",
            spec_alpha_ci,
            |t, c| ok(sort::sort_lines(t, &spec_alpha_ci(c), c)),
        ),
        sort_cmd(
            "sort.natural",
            "Ordenar en orden natural",
            spec_natural,
            |t, c| ok(sort::sort_lines(t, &spec_natural(c), c)),
        ),
        sort_cmd(
            "sort.numeric",
            "Ordenar numéricamente",
            spec_numeric,
            |t, c| ok(sort::sort_lines(t, &spec_numeric(c), c)),
        ),
        sort_cmd(
            "sort.length",
            "Ordenar por longitud",
            spec_length,
            |t, c| ok(sort::sort_lines(t, &spec_length(c), c)),
        ),
        sort_cmd("sort.column", "Ordenar por columna", spec_column, |t, c| {
            ok(sort::sort_lines(t, &spec_column(c), c))
        }),
        sort_cmd(
            "sort.column_numeric",
            "Ordenar por columna (numérico)",
            spec_column_numeric,
            |t, c| ok(sort::sort_lines(t, &spec_column_numeric(c), c)),
        ),
        sort_cmd("sort.shuffle", "Orden aleatorio", spec_shuffle, |t, c| {
            ok(sort::sort_lines(t, &spec_shuffle(c), c))
        }),
        sort_cmd(
            "sort.unique",
            "Ordenar y quitar duplicadas",
            spec_unique,
            |t, c| ok(sort::sort_lines(t, &spec_unique(c), c)),
        ),
        base(
            "sort.dedupe_adjacent",
            "Quitar duplicadas consecutivas",
            None,
            "Ordenar",
            |t, c| ok(sort::dedupe_adjacent(t, c)),
        )
        .lines()
        .on_document()
        .stream(Stream::Stateful(dedupe_adjacent_stream)),
        base(
            "sort.dedupe_global",
            "Quitar duplicadas (conservar la primera)",
            None,
            "Ordenar",
            |t, c| ok(sort::dedupe_global(t, c)),
        )
        .lines()
        .on_document()
        .stream(Stream::Stateful(dedupe_global_stream)),
        sort_by!(
            "sort.words",
            "Ordenar por número de palabras (menos a más)",
            spec_words
        ),
        sort_by!(
            "sort.words_desc",
            "Ordenar por número de palabras (más a menos)",
            spec_words_desc
        ),
        sort_by!(
            "sort.word",
            "Ordenar por la palabra N (la del cursor)",
            spec_word
        ),
        sort_by!(
            "sort.date",
            "Ordenar por fecha y hora (antiguas primero)",
            spec_date
        ),
        sort_by!(
            "sort.date_desc",
            "Ordenar por fecha y hora (recientes primero)",
            spec_date_desc
        ),
        sort_by!(
            "sort.frequency",
            "Ordenar por frecuencia (menos frecuentes primero)",
            spec_frequency
        ),
        sort_by!(
            "sort.frequency_desc",
            "Ordenar por frecuencia (más frecuentes primero)",
            spec_frequency_desc
        ),
        sort_by!(
            "sort.ipv4",
            "Ordenar direcciones IPv4 ascendente",
            spec_ipv4
        ),
        sort_by!(
            "sort.ipv4_desc",
            "Ordenar direcciones IPv4 descendente",
            spec_ipv4_desc
        ),
        sort_by!(
            "sort.ipv6",
            "Ordenar direcciones IPv6 ascendente",
            spec_ipv6
        ),
        sort_by!(
            "sort.ipv6_desc",
            "Ordenar direcciones IPv6 descendente",
            spec_ipv6_desc
        ),
        sort_by!(
            "sort.similarity",
            "Ordenar por similitud con la línea del cursor",
            spec_similarity
        ),
        sort_by!("sort.group_similar", "Agrupar líneas similares", spec_group),
        sort_by!(
            "sort.locale",
            "Ordenar alfabéticamente (regional, sin acentos ni mayúsculas)",
            spec_locale
        ),
        sort_by!(
            "sort.locale_desc",
            "Ordenar alfabéticamente descendente (regional)",
            spec_locale_desc
        ),
        sort_by!(
            "sort.locale_es",
            "Ordenar alfabéticamente (español: ñ después de n)",
            spec_locale_es
        ),
        sort_by!(
            "sort.advanced_repeat",
            "Repetir la última ordenación avanzada",
            spec_advanced
        ),
        base(
            "sort.dedupe_last",
            "Quitar duplicadas (conservar la última)",
            None,
            "Ordenar",
            |t, c| {
                let c = Ctx {
                    dups: dups::DupOptions {
                        keep_last: true,
                        ..Default::default()
                    },
                    ..c.clone()
                };
                ok(dups::delete_duplicates(t, &c))
            },
        )
        .lines()
        .on_document()
        .stream(Stream::TwoPass(dedupe_last_stream)),
        base(
            "sort.dedupe_options",
            "Quitar duplicadas con las opciones avanzadas",
            None,
            "Ordenar",
            |t, c| ok(dups::delete_duplicates(t, c)),
        )
        .lines()
        .on_document()
        .stream(Stream::TwoPass(dedupe_options_stream)),
        base(
            "sort.split_sort",
            "Ordenar cadenas divididas (en la selección)",
            None,
            "Ordenar",
            |t, c| ok(sort::split_strings(t, c, false)),
        )
        .lines(),
        base(
            "sort.split_dedupe",
            "Quitar cadenas divididas duplicadas (en la selección)",
            None,
            "Ordenar",
            |t, c| ok(sort::split_strings(t, c, true)),
        )
        .lines(),
        base(
            "sort.unique_count",
            "Contar líneas únicas",
            None,
            "Ordenar",
            |t, c| ok(sort::unique_count(t, c)),
        )
        .lines()
        .on_document(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn ids_unique_and_categories_valid() {
        let cmds = transform_commands();
        let ids: HashSet<_> = cmds.iter().map(|c| c.id).collect();
        assert_eq!(ids.len(), cmds.len());
        for c in &cmds {
            assert!(
                ["Convertir", "Editar", "Ordenar"].contains(&c.category),
                "{}",
                c.id
            );
            assert!(c.id.contains('.'));
        }
        let shortcuts: Vec<_> = cmds.iter().filter_map(|c| c.shortcut).collect();
        let uniq: HashSet<_> = shortcuts.iter().collect();
        assert_eq!(uniq.len(), shortcuts.len(), "duplicate shortcut");
    }

    #[test]
    fn streaming_closures_agree_with_text_version() {
        let lf = "Hello World\n  fooBar \n\n\n  b\tc\nHello World\nñandú  ";
        let crlf = lf.replace('\n', "\r\n");
        let ctx = Ctx::default();
        for text in [lf, crlf.as_str()] {
            for cmd in transform_commands() {
                let Ok(want) = (cmd.run)(text, &ctx) else {
                    continue;
                };
                let got = match cmd.stream {
                    Stream::None | Stream::Sort(_) => continue,
                    Stream::TwoPass(mk) => {
                        let mut tp = mk(&ctx);
                        for (b, _) in super::super::split_keep(text) {
                            tp.observe(b);
                        }
                        rewrite(text, |l| tp.rewrite(l))
                    }
                    Stream::Line(f) => rewrite(text, |l| f(l, &ctx)),
                    Stream::Stateful(mk) => {
                        let mut f = mk(&ctx);
                        rewrite(text, |l| f(l))
                    }
                };
                assert_eq!(got, want, "{}", cmd.id);
            }
        }
    }

    /// Reference application of a per-line rewrite to a string.
    fn rewrite(text: &str, mut f: impl FnMut(&str) -> LineEdit) -> String {
        let mut out = String::new();
        for (b, e) in super::super::split_keep(text) {
            match f(b) {
                LineEdit::Keep => {
                    out.push_str(b);
                    out.push_str(e);
                }
                LineEdit::Delete => {}
                LineEdit::Replace(n) => {
                    out.push_str(&n);
                    out.push_str(e);
                }
            }
        }
        out
    }
}
