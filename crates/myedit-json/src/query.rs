//! Filter query language: AST, parser (Spanish error messages) and printer.
//!
//! ```text
//! .users[].age >= 30 and .name ~ "^Ana" and exists(.email)
//! not (.status in ["deleted", "banned"]) or length(.tags) > 3
//! all(.items[].price < 100) and .address.city icontains "barcelona"
//! .score is number and .["nombre completo"] startswith "A"
//! ```
//!
//! * Paths: `.` (the record), `.key`, `."any key"`, `.["any key"]`, `[n]`
//!   (negative counts from the end) and `[]` (every element).
//! * Comparisons: `== != > >= < <=` against numbers, `"strings"`, `true`,
//!   `false`, `null`. Strings compare lexicographically.
//! * Text: `contains`, `startswith`, `endswith` and their case-insensitive
//!   forms `icontains`, `istartswith`, `iendswith`; regex `~` and `~*`
//!   (case-insensitive).
//! * `exists(.p)` / `missing(.p)` (also `.p exists`, `.p missing`),
//!   `.p is string` (null, bool, number, int, float, string, object, array),
//!   `.p in [1, "a", null]`, `lower(.p)`, `upper(.p)`, `trim(.p)`,
//!   `substr(.p, 1, 3)`, `cast(.p as int)`, `length(.p)` (array items, string characters or
//!   object keys).
//! * A path with `[]` matches if **any** reached value satisfies the
//!   condition; `all(cond)` requires every reached value to (and at least
//!   one). A missing path makes every comparison false (also `!=`).
//! * `and`/`&&`, `or`/`||`, `not`/`!`, parentheses. Keywords ignore case.

use std::fmt;

/// One step of a path.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Seg {
    Key(String),
    Index(i64),
    Each,
}

/// A path inside a record; empty means the record itself.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Path(pub Vec<Seg>);

fn bare_key(k: &str) -> bool {
    !k.is_empty()
        && k.chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '$' | '@'))
}

fn quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
}

impl fmt::Display for Path {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            return f.write_str(".");
        }
        let mut first = true;
        for s in &self.0 {
            match s {
                Seg::Key(k) if bare_key(k) => write!(f, ".{k}")?,
                Seg::Key(k) => write!(f, ".{}", quote(k))?,
                Seg::Index(i) => {
                    if first {
                        f.write_str(".")?;
                    }
                    write!(f, "[{i}]")?
                }
                Seg::Each => {
                    if first {
                        f.write_str(".")?;
                    }
                    f.write_str("[]")?
                }
            }
            first = false;
        }
        Ok(())
    }
}

impl Path {
    /// Whether the path fans out over array elements.
    pub fn has_each(&self) -> bool {
        self.0.contains(&Seg::Each)
    }
}

/// A literal value in a query.
#[derive(Clone, Debug, PartialEq)]
pub enum Lit {
    Null,
    Bool(bool),
    Int(i64),
    /// Integers above `i64::MAX` (up to `u64::MAX`), compared exactly.
    UInt(u64),
    Float(f64),
    Str(String),
}

impl fmt::Display for Lit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Lit::Null => f.write_str("null"),
            Lit::Bool(b) => write!(f, "{b}"),
            Lit::Int(i) => write!(f, "{i}"),
            Lit::UInt(u) => write!(f, "{u}"),
            Lit::Float(x) => {
                let s = x.to_string();
                if s.contains(['.', 'e', 'E', 'N', 'i']) {
                    f.write_str(&s)
                } else {
                    write!(f, "{s}.0")
                }
            }
            Lit::Str(s) => f.write_str(&quote(s)),
        }
    }
}

impl Lit {
    /// Parses user input from a form field: a JSON literal if it is one,
    /// otherwise the text itself as a string.
    pub fn from_input(s: &str) -> Lit {
        let t = s.trim();
        match t {
            "null" => return Lit::Null,
            "true" => return Lit::Bool(true),
            "false" => return Lit::Bool(false),
            _ => {}
        }
        if let Some(n) = parse_number(t) {
            return n;
        }
        if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
            if let Ok(s) = serde_json::from_str::<String>(t) {
                return Lit::Str(s);
            }
        }
        Lit::Str(s.to_string())
    }
}

pub(crate) fn parse_number(t: &str) -> Option<Lit> {
    let b = t.as_bytes();
    let digits = b.strip_prefix(b"-").unwrap_or(b);
    if digits.first().is_none_or(|c| !c.is_ascii_digit()) {
        return None;
    }
    if !t
        .bytes()
        .all(|c| c.is_ascii_digit() || matches!(c, b'-' | b'+' | b'.' | b'e' | b'E'))
    {
        return None;
    }
    if let Ok(i) = t.parse::<i64>() {
        return Some(Lit::Int(i));
    }
    if let Ok(u) = t.parse::<u64>() {
        return Some(Lit::UInt(u));
    }
    t.parse::<f64>()
        .ok()
        .filter(|x| x.is_finite())
        .map(Lit::Float)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
}

impl CmpOp {
    pub fn symbol(self) -> &'static str {
        match self {
            CmpOp::Eq => "==",
            CmpOp::Ne => "!=",
            CmpOp::Gt => ">",
            CmpOp::Ge => ">=",
            CmpOp::Lt => "<",
            CmpOp::Le => "<=",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StrOp {
    Contains,
    StartsWith,
    EndsWith,
}

impl StrOp {
    pub fn word(self) -> &'static str {
        match self {
            StrOp::Contains => "contains",
            StrOp::StartsWith => "startswith",
            StrOp::EndsWith => "endswith",
        }
    }
}

/// Value types for `is` (dates are ISO 8601 texts).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TypeName {
    Null,
    Bool,
    Number,
    Int,
    Float,
    String,
    Object,
    Array,
    Date,
    DateTime,
}

impl TypeName {
    pub const ALL: [TypeName; 10] = [
        TypeName::Null,
        TypeName::Bool,
        TypeName::Number,
        TypeName::Int,
        TypeName::Float,
        TypeName::String,
        TypeName::Object,
        TypeName::Array,
        TypeName::Date,
        TypeName::DateTime,
    ];

    pub fn word(self) -> &'static str {
        match self {
            TypeName::Null => "null",
            TypeName::Bool => "bool",
            TypeName::Number => "number",
            TypeName::Int => "int",
            TypeName::Float => "float",
            TypeName::String => "string",
            TypeName::Object => "object",
            TypeName::Array => "array",
            TypeName::Date => "date",
            TypeName::DateTime => "datetime",
        }
    }

    pub(crate) fn from_word(w: &str) -> Option<TypeName> {
        Some(match w.to_ascii_lowercase().as_str() {
            "null" => TypeName::Null,
            "bool" | "boolean" => TypeName::Bool,
            "number" => TypeName::Number,
            "int" | "integer" => TypeName::Int,
            "float" | "double" => TypeName::Float,
            "string" | "str" => TypeName::String,
            "object" => TypeName::Object,
            "array" => TypeName::Array,
            "date" => TypeName::Date,
            "datetime" | "timestamp" => TypeName::DateTime,
            _ => return None,
        })
    }
}

/// What a condition tests.
#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    Exists,
    Missing,
    Cmp(CmpOp, Lit),
    Str { op: StrOp, text: String, ci: bool },
    Regex { pattern: String, ci: bool },
    Is(TypeName),
    In(Vec<Lit>),
}

/// Applied to the reached value before testing it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Func {
    #[default]
    Value,
    /// Array items, string characters or object keys.
    Length,
    Lower,
    Upper,
    Trim,
    /// SQL `substr(text, start, len)`: 1-based start, in characters.
    Substr(i64, Option<i64>),
    /// SQL `CAST(x AS type)` to `int`, `float`/`number`, `string`, `bool`,
    /// `date` or `datetime`.
    Cast(TypeName),
}

impl Func {
    /// Writes `func(path)` in the query language.
    pub fn wrap(&self, path: &str) -> String {
        match self {
            Func::Value => path.to_string(),
            Func::Length => format!("length({path})"),
            Func::Lower => format!("lower({path})"),
            Func::Upper => format!("upper({path})"),
            Func::Trim => format!("trim({path})"),
            Func::Substr(s, None) => format!("substr({path}, {s})"),
            Func::Substr(s, Some(l)) => format!("substr({path}, {s}, {l})"),
            Func::Cast(t) => format!("cast({path} as {})", t.word()),
        }
    }
}

/// How a fan-out path (`[]`) combines its values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Quant {
    #[default]
    Any,
    All,
}

/// One condition on a path.
#[derive(Clone, Debug, PartialEq)]
pub struct Cond {
    pub quant: Quant,
    pub func: Func,
    pub path: Path,
    pub op: Op,
}

impl Cond {
    pub fn new(path: Path, op: Op) -> Cond {
        Cond {
            quant: Quant::Any,
            func: Func::Value,
            path,
            op,
        }
    }
}

/// A filter expression (the structured form the UI builder produces).
#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Cond(Cond),
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Not(Box<Expr>),
}

impl fmt::Display for Cond {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.quant == Quant::All {
            f.write_str("all(")?;
        }
        match &self.op {
            Op::Exists => write!(f, "exists({})", self.path)?,
            Op::Missing => write!(f, "missing({})", self.path)?,
            op => {
                f.write_str(&self.func.wrap(&self.path.to_string()))?;
                match op {
                    Op::Cmp(c, l) => write!(f, " {} {l}", c.symbol())?,
                    Op::Str { op, text, ci } => write!(
                        f,
                        " {}{} {}",
                        if *ci { "i" } else { "" },
                        op.word(),
                        quote(text)
                    )?,
                    Op::Regex { pattern, ci } => {
                        write!(f, " {} {}", if *ci { "~*" } else { "~" }, quote(pattern))?
                    }
                    Op::Is(t) => write!(f, " is {}", t.word())?,
                    Op::In(v) => {
                        f.write_str(" in [")?;
                        for (i, l) in v.iter().enumerate() {
                            if i > 0 {
                                f.write_str(", ")?;
                            }
                            write!(f, "{l}")?;
                        }
                        f.write_str("]")?;
                    }
                    Op::Exists | Op::Missing => unreachable!(),
                }
            }
        }
        if self.quant == Quant::All {
            f.write_str(")")?;
        }
        Ok(())
    }
}

impl fmt::Display for Expr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn list(f: &mut fmt::Formatter<'_>, v: &[Expr], sep: &str, paren_or: bool) -> fmt::Result {
            for (i, e) in v.iter().enumerate() {
                if i > 0 {
                    f.write_str(sep)?;
                }
                let paren = paren_or && matches!(e, Expr::Or(_));
                if paren {
                    write!(f, "({e})")?;
                } else {
                    write!(f, "{e}")?;
                }
            }
            Ok(())
        }
        match self {
            Expr::Cond(c) => write!(f, "{c}"),
            Expr::And(v) => list(f, v, " and ", true),
            Expr::Or(v) => list(f, v, " or ", false),
            Expr::Not(e) => match **e {
                Expr::Cond(_) | Expr::Not(_) => write!(f, "not {e}"),
                _ => write!(f, "not ({e})"),
            },
        }
    }
}

/// A query syntax error, with the (1-based) column where it was found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryError {
    pub column: usize,
    pub message: String,
}

impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Columna {}: {}", self.column, self.message)
    }
}

impl std::error::Error for QueryError {}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    LParen,
    RParen,
    LBrack,
    RBrack,
    Comma,
    Op(&'static str),
    Str(String),
    Num(Lit),
    Word(String),
    Path(Path),
    End,
}

fn describe(t: &Tok) -> String {
    match t {
        Tok::LParen => "«(»".into(),
        Tok::RParen => "«)»".into(),
        Tok::LBrack => "«[»".into(),
        Tok::RBrack => "«]»".into(),
        Tok::Comma => "«,»".into(),
        Tok::Op(o) => format!("«{o}»"),
        Tok::Str(s) => format!("el texto {}", quote(s)),
        Tok::Num(n) => format!("el número {n}"),
        Tok::Word(w) => format!("«{w}»"),
        Tok::Path(p) => format!("la ruta {p}"),
        Tok::End => "el final de la consulta".into(),
    }
}

struct Lexer<'a> {
    s: &'a str,
    i: usize,
}

fn key_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '$' | '@')
}

impl<'a> Lexer<'a> {
    fn col(&self, byte: usize) -> usize {
        self.s[..byte].chars().count() + 1
    }

    fn err(&self, byte: usize, msg: impl Into<String>) -> QueryError {
        QueryError {
            column: self.col(byte),
            message: msg.into(),
        }
    }

    fn peek(&self) -> Option<char> {
        self.s[self.i..].chars().next()
    }

    fn string(&mut self) -> Result<String, QueryError> {
        let start = self.i;
        let q = self.peek().unwrap();
        self.i += 1;
        let mut out = String::new();
        loop {
            let Some(c) = self.peek() else {
                return Err(self.err(start, "Texto sin cerrar: falta la comilla final"));
            };
            self.i += c.len_utf8();
            if c == q {
                return Ok(out);
            }
            if c != '\\' {
                out.push(c);
                continue;
            }
            let at = self.i - 1;
            let Some(e) = self.peek() else {
                return Err(self.err(start, "Texto sin cerrar: falta la comilla final"));
            };
            self.i += e.len_utf8();
            match e {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'b' => out.push('\u{8}'),
                'f' => out.push('\u{c}'),
                '/' | '\\' | '"' | '\'' => out.push(e),
                'u' => {
                    let hex = self
                        .s
                        .get(self.i..self.i + 4)
                        .ok_or_else(|| self.err(at, "Secuencia \\u incompleta"))?;
                    let v = u32::from_str_radix(hex, 16)
                        .map_err(|_| self.err(at, "Secuencia \\u no válida"))?;
                    self.i += 4;
                    out.push(char::from_u32(v).unwrap_or('\u{fffd}'));
                }
                // Unknown escapes are kept as typed (handy in regexes: "\d").
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
        }
    }

    fn path(&mut self) -> Result<Path, QueryError> {
        let mut segs = Vec::new();
        // At a '.' or '['.
        loop {
            match self.peek() {
                Some('.') => {
                    self.i += 1;
                    match self.peek() {
                        Some('"') | Some('\'') => segs.push(Seg::Key(self.string()?)),
                        Some(c) if key_char(c) => {
                            let s = self.i;
                            while self.peek().is_some_and(key_char) {
                                self.i += self.peek().unwrap().len_utf8();
                            }
                            segs.push(Seg::Key(self.s[s..self.i].to_string()));
                        }
                        Some('[') => {}
                        _ => {
                            if !segs.is_empty() {
                                return Err(self.err(
                                    self.i - 1,
                                    "Se esperaba un nombre de campo después de «.»",
                                ));
                            }
                        }
                    }
                }
                Some('[') => {
                    let at = self.i;
                    self.i += 1;
                    self.skip_ws();
                    match self.peek() {
                        Some(']') => segs.push(Seg::Each),
                        Some('"') | Some('\'') => {
                            segs.push(Seg::Key(self.string()?));
                            self.skip_ws();
                        }
                        Some(c) if c == '-' || c.is_ascii_digit() => {
                            let s = self.i;
                            self.i += 1;
                            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                                self.i += 1;
                            }
                            let n = self.s[s..self.i].parse::<i64>().map_err(|_| self.err(s, "Índice de array no válido"))?;
                            segs.push(Seg::Index(n));
                            self.skip_ws();
                        }
                        _ => return Err(self.err(at, "Dentro de «[ ]» va un índice (0, -1…), un \"campo\" o nada (todos los elementos)")),
                    }
                    if self.peek() != Some(']') {
                        return Err(self.err(at, "Falta cerrar el corchete «]»"));
                    }
                    self.i += 1;
                }
                _ => return Ok(Path(segs)),
            }
        }
    }

    fn skip_ws(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.i += self.peek().unwrap().len_utf8();
        }
    }

    fn next(&mut self) -> Result<(usize, Tok), QueryError> {
        self.skip_ws();
        let at = self.i;
        let Some(c) = self.peek() else {
            return Ok((at, Tok::End));
        };
        let rest = &self.s[self.i..];
        for op in [
            "==", "!=", ">=", "<=", "&&", "||", "~*", ">", "<", "~", "!", "=",
        ] {
            if rest.starts_with(op) {
                self.i += op.len();
                let op = if op == "=" { "==" } else { op };
                return Ok((at, Tok::Op(op)));
            }
        }
        let tok = match c {
            '(' => {
                self.i += 1;
                Tok::LParen
            }
            ')' => {
                self.i += 1;
                Tok::RParen
            }
            '[' => {
                self.i += 1;
                Tok::LBrack
            }
            ']' => {
                self.i += 1;
                Tok::RBrack
            }
            ',' => {
                self.i += 1;
                Tok::Comma
            }
            '.' => Tok::Path(self.path()?),
            '"' | '\'' => Tok::Str(self.string()?),
            c if c == '-' || c.is_ascii_digit() => {
                let s = self.i;
                self.i += 1;
                while self
                    .peek()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-'))
                {
                    self.i += 1;
                }
                let t = &self.s[s..self.i];
                Tok::Num(
                    parse_number(t)
                        .ok_or_else(|| self.err(s, format!("Número no válido «{t}»")))?,
                )
            }
            c if c.is_alphabetic() || c == '_' => {
                let s = self.i;
                while self.peek().is_some_and(|c| c.is_alphanumeric() || c == '_') {
                    self.i += self.peek().unwrap().len_utf8();
                }
                Tok::Word(self.s[s..self.i].to_string())
            }
            other => return Err(self.err(at, format!("Carácter inesperado «{other}»"))),
        };
        Ok((at, tok))
    }
}

struct Parser<'a> {
    lx: Lexer<'a>,
    tok: Tok,
    at: usize,
    /// Current nesting of `not` / `(`: the parser recurses once per level.
    depth: usize,
}

/// Maximum nesting of parentheses and `not` in a query. The parser, the
/// compiler, the evaluator, `Display` and `Drop` all recurse once per level,
/// so this keeps every tree a query can produce far from a stack overflow.
pub const MAX_QUERY_DEPTH: usize = 64;

fn too_deep_message() -> String {
    format!("Consulta demasiado anidada (máx. {MAX_QUERY_DEPTH} niveles)")
}

/// Nesting depth of an expression (iterative: safe on any tree).
pub fn expr_depth(e: &Expr) -> usize {
    let mut max = 0;
    let mut stack = vec![(e, 1usize)];
    while let Some((e, d)) = stack.pop() {
        max = max.max(d);
        match e {
            Expr::Cond(_) => {}
            Expr::And(v) | Expr::Or(v) => stack.extend(v.iter().map(|x| (x, d + 1))),
            Expr::Not(x) => stack.push((x, d + 1)),
        }
    }
    max
}

/// Rejects expressions nested deeper than the parser would ever produce.
pub fn check_depth(e: &Expr) -> Result<(), QueryError> {
    // A parsed query has a top Or/And pair, up to an Or/And pair per `(`
    // and one level per `not`, plus the leaf: at most 2 * MAX_QUERY_DEPTH + 3.
    if expr_depth(e) > 2 * MAX_QUERY_DEPTH + 3 {
        return Err(QueryError {
            column: 1,
            message: too_deep_message(),
        });
    }
    Ok(())
}

const VALUE_HINT: &str = "un valor: número, \"texto\", true, false o null";

impl<'a> Parser<'a> {
    fn new(s: &'a str) -> Result<Parser<'a>, QueryError> {
        let mut lx = Lexer { s, i: 0 };
        let (at, tok) = lx.next()?;
        Ok(Parser {
            lx,
            tok,
            at,
            depth: 0,
        })
    }

    fn bump(&mut self) -> Result<Tok, QueryError> {
        let (at, tok) = self.lx.next()?;
        self.at = at;
        Ok(std::mem::replace(&mut self.tok, tok))
    }

    fn err(&self, msg: impl Into<String>) -> QueryError {
        self.lx.err(self.at, msg)
    }

    fn unexpected(&self, wanted: &str) -> QueryError {
        self.err(format!(
            "Se esperaba {wanted} y se encontró {}",
            describe(&self.tok)
        ))
    }

    fn word_is(&self, w: &str) -> bool {
        matches!(&self.tok, Tok::Word(x) if x.eq_ignore_ascii_case(w))
    }

    fn expect(&mut self, t: Tok, what: &str) -> Result<(), QueryError> {
        if self.tok == t {
            self.bump()?;
            Ok(())
        } else {
            Err(self.unexpected(what))
        }
    }

    fn or(&mut self) -> Result<Expr, QueryError> {
        let mut v = vec![self.and()?];
        while self.word_is("or") || self.tok == Tok::Op("||") {
            self.bump()?;
            v.push(self.and()?);
        }
        Ok(if v.len() == 1 {
            v.pop().unwrap()
        } else {
            Expr::Or(v)
        })
    }

    fn and(&mut self) -> Result<Expr, QueryError> {
        let mut v = vec![self.unary()?];
        while self.word_is("and") || self.tok == Tok::Op("&&") {
            self.bump()?;
            v.push(self.unary()?);
        }
        Ok(if v.len() == 1 {
            v.pop().unwrap()
        } else {
            Expr::And(v)
        })
    }

    fn enter(&mut self) -> Result<(), QueryError> {
        if self.depth >= MAX_QUERY_DEPTH {
            return Err(self.err(too_deep_message()));
        }
        self.depth += 1;
        Ok(())
    }

    fn unary(&mut self) -> Result<Expr, QueryError> {
        if self.word_is("not") || self.tok == Tok::Op("!") {
            self.enter()?;
            self.bump()?;
            let e = self.unary()?;
            self.depth -= 1;
            return Ok(Expr::Not(Box::new(e)));
        }
        if self.tok == Tok::LParen {
            let open = self.at;
            self.enter()?;
            self.bump()?;
            let e = self.or()?;
            self.depth -= 1;
            if self.tok != Tok::RParen {
                return Err(match self.tok {
                    Tok::End => self.lx.err(open, "Falta cerrar este paréntesis"),
                    _ => self.unexpected("«)», «and» u «or»"),
                });
            }
            self.bump()?;
            return Ok(e);
        }
        let quant = if self.word_is("all") {
            Some(Quant::All)
        } else if self.word_is("any") {
            Some(Quant::Any)
        } else {
            None
        };
        if let Some(q) = quant {
            self.bump()?;
            self.expect(Tok::LParen, "«(» después de all/any")?;
            let mut c = self.cond()?;
            if self.tok != Tok::RParen {
                return Err(self.unexpected("«)»: all()/any() admiten una sola condición"));
            }
            self.bump()?;
            c.quant = q;
            return Ok(Expr::Cond(c));
        }
        Ok(Expr::Cond(self.cond()?))
    }

    fn path_arg(&mut self) -> Result<Path, QueryError> {
        self.expect(Tok::LParen, "«(»")?;
        let p = match self.bump()? {
            Tok::Path(p) => p,
            _ => {
                return Err(self
                    .lx
                    .err(self.at, "Se esperaba una ruta, por ejemplo .nombre"))
            }
        };
        // `bump` already advanced; error positions refer to the new token.
        self.expect(Tok::RParen, "«)»")?;
        Ok(p)
    }

    fn int_arg(&mut self) -> Result<i64, QueryError> {
        match self.tok.clone() {
            Tok::Num(Lit::Int(i)) => {
                self.bump()?;
                Ok(i)
            }
            _ => Err(self.unexpected("un número entero")),
        }
    }

    fn literal(&mut self) -> Result<Lit, QueryError> {
        let l = match &self.tok {
            Tok::Str(s) => Lit::Str(s.clone()),
            Tok::Num(n) => n.clone(),
            Tok::Word(w) if w.eq_ignore_ascii_case("null") => Lit::Null,
            Tok::Word(w) if w.eq_ignore_ascii_case("true") => Lit::Bool(true),
            Tok::Word(w) if w.eq_ignore_ascii_case("false") => Lit::Bool(false),
            Tok::Word(w) => {
                return Err(self.err(format!(
                    "«{w}» no es un valor; si es texto, ponlo entre comillas: \"{w}\""
                )));
            }
            _ => return Err(self.unexpected(VALUE_HINT)),
        };
        self.bump()?;
        Ok(l)
    }

    fn text(&mut self, what: &str) -> Result<String, QueryError> {
        match &self.tok {
            Tok::Str(s) => {
                let s = s.clone();
                self.bump()?;
                Ok(s)
            }
            _ => Err(self.unexpected(what)),
        }
    }

    fn cond(&mut self) -> Result<Cond, QueryError> {
        for (w, op) in [("exists", Op::Exists), ("missing", Op::Missing)] {
            if self.word_is(w) {
                self.bump()?;
                let p = self.path_arg()?;
                return Ok(Cond::new(p, op));
            }
        }
        let (func, path) = if self.word_is("length") || self.word_is("len") {
            self.bump()?;
            (Func::Length, self.path_arg()?)
        } else if self.word_is("lower") || self.word_is("upper") || self.word_is("trim") {
            let f = match &self.tok {
                Tok::Word(w) if w.eq_ignore_ascii_case("lower") => Func::Lower,
                Tok::Word(w) if w.eq_ignore_ascii_case("upper") => Func::Upper,
                _ => Func::Trim,
            };
            self.bump()?;
            (f, self.path_arg()?)
        } else if self.word_is("substr") || self.word_is("cast") {
            let substr = self.word_is("substr");
            self.bump()?;
            self.expect(Tok::LParen, "«(»")?;
            let p = match self.bump()? {
                Tok::Path(p) => p,
                _ => {
                    return Err(self
                        .lx
                        .err(self.at, "Se esperaba una ruta, por ejemplo .nombre"))
                }
            };
            let f = if substr {
                self.expect(Tok::Comma, "«,» y la posición inicial")?;
                let start = self.int_arg()?;
                let len = if self.tok == Tok::Comma {
                    self.bump()?;
                    Some(self.int_arg()?)
                } else {
                    None
                };
                Func::Substr(start, len)
            } else {
                if !self.word_is("as") {
                    return Err(self.unexpected("«as» y un tipo, por ejemplo cast(.x as int)"));
                }
                self.bump()?;
                let t = match &self.tok {
                    Tok::Word(w) => TypeName::from_word(w),
                    _ => None,
                };
                let Some(t) = t else {
                    return Err(self
                        .unexpected("un tipo: int, float, number, string, bool, date o datetime"));
                };
                self.bump()?;
                Func::Cast(t)
            };
            self.expect(Tok::RParen, "«)»")?;
            (f, p)
        } else {
            match &self.tok {
                Tok::Path(p) => {
                    let p = p.clone();
                    self.bump()?;
                    (Func::Value, p)
                }
                Tok::End => return Err(self.err("La consulta está incompleta: falta una condición, por ejemplo .edad > 30")),
                _ => return Err(self.unexpected("una condición que empiece por una ruta (.campo), exists(…), missing(…), length(…), all(…) o not")),
            }
        };
        let op_at = self.at;
        let op = match self.tok.clone() {
            Tok::Op(o @ ("==" | "!=" | ">" | ">=" | "<" | "<=")) => {
                self.bump()?;
                let c = match o {
                    "==" => CmpOp::Eq,
                    "!=" => CmpOp::Ne,
                    ">" => CmpOp::Gt,
                    ">=" => CmpOp::Ge,
                    "<" => CmpOp::Lt,
                    _ => CmpOp::Le,
                };
                Op::Cmp(c, self.literal()?)
            }
            Tok::Op(o @ ("~" | "~*")) => {
                self.bump()?;
                let at = self.at;
                let pattern = self.text("una expresión regular entre comillas")?;
                let ci = o == "~*";
                if let Err(e) = regex::RegexBuilder::new(&pattern)
                    .case_insensitive(ci)
                    .build()
                {
                    let msg = e.to_string();
                    let short = msg
                        .lines()
                        .last()
                        .unwrap_or(&msg)
                        .trim()
                        .trim_start_matches("error: ");
                    return Err(self
                        .lx
                        .err(at, format!("Expresión regular no válida: {short}")));
                }
                Op::Regex { pattern, ci }
            }
            Tok::Word(w) => {
                let lw = w.to_ascii_lowercase();
                self.bump()?;
                match lw.as_str() {
                    "contains" | "icontains" | "startswith" | "istartswith" | "endswith"
                    | "iendswith" => {
                        let ci = lw.starts_with('i');
                        let op = match lw.trim_start_matches('i') {
                            "contains" => StrOp::Contains,
                            "startswith" => StrOp::StartsWith,
                            _ => StrOp::EndsWith,
                        };
                        Op::Str {
                            op,
                            text: self
                                .text(&format!("un texto entre comillas después de «{w}»"))?,
                            ci,
                        }
                    }
                    "is" => {
                        let t = match &self.tok {
                            Tok::Word(t) => TypeName::from_word(t),
                            _ => None,
                        };
                        match t {
                            Some(t) => {
                                self.bump()?;
                                Op::Is(t)
                            }
                            None => {
                                return Err(self.unexpected("un tipo: null, bool, number, int, float, string, object, array, date o datetime"));
                            }
                        }
                    }
                    "in" => {
                        self.expect(Tok::LBrack, "«[» con la lista de valores")?;
                        let mut v = Vec::new();
                        if self.tok != Tok::RBrack {
                            loop {
                                v.push(self.literal()?);
                                if self.tok == Tok::Comma {
                                    self.bump()?;
                                } else {
                                    break;
                                }
                            }
                        }
                        self.expect(Tok::RBrack, "«,» o «]»")?;
                        Op::In(v)
                    }
                    "exists" if func == Func::Value => Op::Exists,
                    "missing" if func == Func::Value => Op::Missing,
                    _ => return Err(self.lx.err(op_at, format!("Operador desconocido «{w}»"))),
                }
            }
            Tok::End => {
                return Err(self.err(format!(
                    "Falta el operador después de {path}: ==, !=, >, <, contains, ~, is, in…"
                )))
            }
            _ => {
                return Err(self.unexpected(
                    "un operador (==, !=, >, >=, <, <=, contains, startswith, endswith, ~, is, in)",
                ))
            }
        };
        Ok(Cond {
            quant: Quant::Any,
            func,
            path,
            op,
        })
    }
}

/// Parses a filter query (see the module docs for the syntax).
pub fn parse_query(s: &str) -> Result<Expr, QueryError> {
    if s.trim().is_empty() {
        return Err(QueryError {
            column: 1,
            message: "La consulta está vacía".into(),
        });
    }
    let mut p = Parser::new(s)?;
    let e = p.or()?;
    if p.tok != Tok::End {
        return Err(p.err(format!(
            "Sobra {} al final; ¿falta «and» u «or»?",
            describe(&p.tok)
        )));
    }
    Ok(e)
}

/// Parses a path such as `.users[].address.city`.
pub fn parse_path(s: &str) -> Result<Path, QueryError> {
    let t = s.trim();
    let mut lx = Lexer { s: t, i: 0 };
    if !t.starts_with('.') {
        return Err(lx.err(0, "Una ruta empieza por «.», por ejemplo .nombre"));
    }
    let p = lx.path()?;
    if lx.i != t.len() {
        return Err(lx.err(lx.i, "Texto inesperado en la ruta"));
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt(s: &str) -> String {
        parse_query(s).unwrap().to_string()
    }

    #[test]
    fn parses_and_prints() {
        assert_eq!(
            rt(".users[].age >= 30 and .name ~ \"^Ana\" and exists(.email)"),
            ".users[].age >= 30 and .name ~ \"^Ana\" and exists(.email)"
        );
        assert_eq!(
            rt(".a == 1 OR .b = 'x' && !(.c != null)"),
            ".a == 1 or .b == \"x\" and not .c != null"
        );
        assert_eq!(
            rt("(.a == 1 or .b == 2) and .c is string"),
            "(.a == 1 or .b == 2) and .c is string"
        );
        assert_eq!(rt("not (.a == 1 and .b == 2)"), "not (.a == 1 and .b == 2)");
        assert_eq!(
            rt("all(.items[].price < 100.5)"),
            "all(.items[].price < 100.5)"
        );
        assert_eq!(rt("length(.tags) > 3"), "length(.tags) > 3");
        assert_eq!(rt(".s ICONTAINS \"Bar\""), ".s icontains \"Bar\"");
        assert_eq!(
            rt(".status in [\"a\", 1, null]"),
            ".status in [\"a\", 1, null]"
        );
        assert_eq!(
            rt(".[\"nombre completo\"] startswith \"A\""),
            ".\"nombre completo\" startswith \"A\""
        );
        assert_eq!(rt(".a[0].b[-1] exists"), "exists(.a[0].b[-1])");
        assert_eq!(rt(". is object"), ". is object");
        assert_eq!(rt(".[] == 1"), ".[] == 1");
        assert_eq!(rt(".x ~* \"\\d+\""), ".x ~* \"\\\\d+\"");
        assert_eq!(rt(".f == 1.0"), ".f == 1.0");
        assert_eq!(rt(".n == -12"), ".n == -12");
        assert_eq!(rt(".ñandú == \"sí\""), ".ñandú == \"sí\"");
    }

    #[test]
    fn errors_are_spanish_with_column() {
        let e = parse_query(".a >= ").unwrap_err();
        assert_eq!(e.column, 7);
        assert!(e.message.contains("Se esperaba un valor"), "{e}");
        let e = parse_query("(.a == 1").unwrap_err();
        assert_eq!(e.column, 1);
        assert!(e.message.contains("paréntesis"));
        let e = parse_query(".a == hola").unwrap_err();
        assert_eq!(e.column, 7);
        assert!(e.message.contains("entre comillas"));
        let e = parse_query(".a ~ \"(\"").unwrap_err();
        assert!(e.message.starts_with("Expresión regular no válida"), "{e}");
        assert_eq!(e.column, 6);
        let e = parse_query(".a == 1 .b == 2").unwrap_err();
        assert!(e.message.contains("Sobra"), "{e}");
        assert_eq!(e.column, 9);
        let e = parse_query(".a is texto").unwrap_err();
        assert!(e.message.contains("un tipo"));
        assert!(parse_query("").unwrap_err().message.contains("vacía"));
        assert!(parse_query(".a")
            .unwrap_err()
            .message
            .contains("Falta el operador"));
        assert!(parse_query(".a == \"x")
            .unwrap_err()
            .message
            .contains("sin cerrar"));
        assert!(parse_query(".a foo 3")
            .unwrap_err()
            .message
            .contains("Operador desconocido"));
        assert_eq!(parse_query("é .a").unwrap_err().column, 1);
        assert_eq!(parse_query("ñ == 1").unwrap_err().column, 1);
    }

    #[test]
    fn paths_and_inputs() {
        assert_eq!(parse_path(".a.b[]").unwrap().to_string(), ".a.b[]");
        assert_eq!(parse_path(".").unwrap(), Path::default());
        assert!(parse_path("a").is_err());
        assert_eq!(Lit::from_input("12"), Lit::Int(12));
        assert_eq!(Lit::from_input("1.5"), Lit::Float(1.5));
        assert_eq!(Lit::from_input("Ana"), Lit::Str("Ana".into()));
        assert_eq!(Lit::from_input("\"12\""), Lit::Str("12".into()));
        assert_eq!(Lit::from_input("null"), Lit::Null);
        assert_eq!(Lit::from_input("18446744073709551615"), Lit::UInt(u64::MAX));
        assert_eq!(Lit::from_input("-9223372036854775808"), Lit::Int(i64::MIN));
        assert_eq!(
            rt(".n == 18446744073709551614"),
            ".n == 18446744073709551614"
        );
    }

    #[test]
    fn deep_nesting_is_an_error_not_a_stack_overflow() {
        let msg = format!("Consulta demasiado anidada (máx. {MAX_QUERY_DEPTH} niveles)");
        let q = format!("{}.a == 1{}", "(".repeat(700), ")".repeat(700));
        assert_eq!(parse_query(&q).unwrap_err().message, msg);
        let q = format!("{}.a == 1", "not ".repeat(700));
        assert_eq!(parse_query(&q).unwrap_err().message, msg);
        let q = format!("{}.a == 1", "!".repeat(700));
        assert_eq!(parse_query(&q).unwrap_err().message, msg);
        // Unclosed: still the depth error, never a crash.
        assert_eq!(parse_query(&"(".repeat(700)).unwrap_err().message, msg);
        // Mixed nesting at the limit parses, prints and reparses.
        let mut q = String::from(".a == 1");
        for i in 0..MAX_QUERY_DEPTH / 2 {
            q = if i % 2 == 0 {
                format!("not ({q} or .b == {i})")
            } else {
                format!("({q} and .c == {i})")
            };
        }
        let e = parse_query(&q).unwrap();
        assert!(check_depth(&e).is_ok());
        assert_eq!(parse_query(&e.to_string()).unwrap(), e);
        let q = format!(
            "{}.a == 1{}",
            "(".repeat(MAX_QUERY_DEPTH),
            ")".repeat(MAX_QUERY_DEPTH)
        );
        assert!(parse_query(&q).is_ok());
        let q = format!(
            "{}.a == 1{}",
            "(".repeat(MAX_QUERY_DEPTH + 1),
            ")".repeat(MAX_QUERY_DEPTH + 1)
        );
        assert!(parse_query(&q).is_err());
        // Structured expressions are checked too.
        let mut e = Expr::Cond(Cond::new(Path::default(), Op::Exists));
        for _ in 0..1000 {
            e = Expr::Not(Box::new(e));
        }
        assert_eq!(check_depth(&e).unwrap_err().message, msg);
        // Dismantle iteratively so the test itself does not overflow on Drop.
        while let Expr::Not(inner) = e {
            e = *inner;
        }
    }
}
