//! Compiled filters: evaluation on records and the literal pre-filter.

use crate::records::{date_key, iso_like, DateKey};
use std::cmp::Ordering;

use memchr::memmem::Finder;
use regex::{Regex, RegexBuilder};

use std::borrow::Cow;

use crate::query::{
    check_depth, parse_number, parse_query, CmpOp, Cond, Expr, Func, Lit, Op, Path, Quant,
    QueryError, Seg, StrOp, TypeName,
};
use crate::value::{parse, InvalidJson, JVal, Need};

/// Literals that must appear in the raw bytes of a matching record.
#[derive(Debug)]
enum Pre {
    True,
    Lit(Box<Finder<'static>>),
    All(Vec<Pre>),
    Any(Vec<Pre>),
}

impl Pre {
    fn check(&self, b: &[u8]) -> bool {
        match self {
            Pre::True => true,
            Pre::Lit(f) => f.find(b).is_some(),
            Pre::All(v) => v.iter().all(|p| p.check(b)),
            Pre::Any(v) => v.iter().any(|p| p.check(b)),
        }
    }

    fn all(v: Vec<Pre>) -> Pre {
        let v: Vec<Pre> = v.into_iter().filter(|p| !matches!(p, Pre::True)).collect();
        match v.len() {
            0 => Pre::True,
            1 => v.into_iter().next().unwrap(),
            _ => Pre::All(v),
        }
    }

    fn any(v: Vec<Pre>) -> Pre {
        if v.is_empty() || v.iter().any(|p| matches!(p, Pre::True)) {
            return Pre::True;
        }
        if v.len() == 1 {
            return v.into_iter().next().unwrap();
        }
        Pre::Any(v)
    }

    /// The longest literal every match must contain (for chunk-level search).
    fn mandatory(&self) -> Option<&Finder<'static>> {
        match self {
            Pre::Lit(f) => Some(f),
            Pre::All(v) => v
                .iter()
                .filter_map(|p| p.mandatory())
                .max_by_key(|f| f.needle().len()),
            _ => None,
        }
    }
}

/// Text that JSON writers never escape, so it appears verbatim in the raw
/// record (writers may escape non-ASCII, `/`, `<`, `>`, `&`, `'`).
fn verbatim(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            (0x20..0x7f).contains(&b)
                && !matches!(b, b'"' | b'\\' | b'/' | b'<' | b'>' | b'&' | b'\'')
        })
}

fn lit(bytes: String) -> Pre {
    Pre::Lit(Box::new(Finder::new(bytes.as_bytes()).into_owned()))
}

fn pre_of(e: &Expr) -> Pre {
    match e {
        Expr::And(v) => Pre::all(v.iter().map(pre_of).collect()),
        Expr::Or(v) => Pre::any(v.iter().map(pre_of).collect()),
        Expr::Not(_) => Pre::True,
        Expr::Cond(c) => {
            if c.op == Op::Missing {
                return Pre::True;
            }
            // Every comparison needs the path to exist: its keys are there.
            let mut v: Vec<Pre> = c
                .path
                .0
                .iter()
                .filter_map(|s| match s {
                    Seg::Key(k) if verbatim(k) => Some(lit(format!("\"{k}\""))),
                    _ => None,
                })
                .collect();
            if c.func == Func::Value {
                let s_lit = |l: &Lit| match l {
                    Lit::Str(s) if verbatim(s) => Some(lit(format!("\"{s}\""))),
                    Lit::Bool(b) => Some(lit(b.to_string())),
                    Lit::Null => Some(lit("null".into())),
                    _ => None,
                };
                match &c.op {
                    Op::Cmp(CmpOp::Eq, l) => v.extend(s_lit(l)),
                    Op::In(ls) => {
                        let alts: Vec<Option<Pre>> = ls.iter().map(s_lit).collect();
                        if !alts.is_empty() && alts.iter().all(Option::is_some) {
                            v.push(Pre::any(alts.into_iter().flatten().collect()));
                        }
                    }
                    Op::Str {
                        op,
                        text,
                        ci: false,
                    } if verbatim(text) => v.push(match op {
                        StrOp::Contains => lit(text.clone()),
                        StrOp::StartsWith => lit(format!("\"{text}")),
                        StrOp::EndsWith => lit(format!("{text}\"")),
                    }),
                    _ => {}
                }
            }
            Pre::all(v)
        }
    }
}

/// Text that CSV / SQL writers keep verbatim (quotes are doubled or
/// escaped, so texts with quotes, backslashes or line breaks are not used;
/// numbers may be written in several ways, so number-like texts neither).
fn verbatim_tab(s: &str) -> bool {
    !s.is_empty()
        && !s.contains(['"', '\'', '\\', '\n', '\r'])
        && parse_number(s.trim()).is_none()
        && !s.eq_ignore_ascii_case("true")
        && !s.eq_ignore_ascii_case("false")
}

/// Pre-filter for CSV / SQL rows: only literal texts the matching value
/// must contain (field names never appear in a row).
fn pre_tab_of(e: &Expr) -> Pre {
    match e {
        Expr::And(v) => Pre::all(v.iter().map(pre_tab_of).collect()),
        Expr::Or(v) => Pre::any(v.iter().map(pre_tab_of).collect()),
        Expr::Not(_) => Pre::True,
        Expr::Cond(c) if c.func == Func::Value => match &c.op {
            Op::Cmp(CmpOp::Eq, Lit::Str(s)) if verbatim_tab(s) => lit(s.clone()),
            Op::In(ls) if !ls.is_empty() => {
                let alts: Vec<Option<Pre>> = ls
                    .iter()
                    .map(|l| match l {
                        Lit::Str(s) if verbatim_tab(s) => Some(lit(s.clone())),
                        _ => None,
                    })
                    .collect();
                if alts.iter().all(Option::is_some) {
                    Pre::any(alts.into_iter().flatten().collect())
                } else {
                    Pre::True
                }
            }
            Op::Str {
                text, ci: false, ..
            } if verbatim_tab(text) => lit(text.clone()),
            _ => Pre::True,
        },
        Expr::Cond(_) => Pre::True,
    }
}

/// Rewrites top-level column index paths (`.[2]`, `.[-1]`) into column
/// names.
fn bind_paths(e: &Expr, cols: &[String], changed: &mut bool) -> Expr {
    match e {
        Expr::And(v) => Expr::And(v.iter().map(|x| bind_paths(x, cols, changed)).collect()),
        Expr::Or(v) => Expr::Or(v.iter().map(|x| bind_paths(x, cols, changed)).collect()),
        Expr::Not(x) => Expr::Not(Box::new(bind_paths(x, cols, changed))),
        Expr::Cond(c) => {
            let mut c = c.clone();
            c.path = bind_path(&c.path, cols, changed);
            Expr::Cond(c)
        }
    }
}

/// A path whose first segment is a column index, with the column's name.
pub fn bind_path(p: &Path, cols: &[String], changed: &mut bool) -> Path {
    let mut p = p.clone();
    if let Some(Seg::Index(i)) = p.0.first() {
        let idx = if *i < 0 { cols.len() as i64 + i } else { *i };
        if let Some(name) = usize::try_from(idx).ok().and_then(|i| cols.get(i)) {
            p.0[0] = Seg::Key(name.clone());
            *changed = true;
        }
    }
    p
}

/// A condition ready to run.
#[derive(Debug)]
struct CCond {
    cond: Cond,
    regex: Option<Regex>,
    /// The literal of `<`, `<=`, `>`, `>=` when it is a date: the values are
    /// then compared as dates, whatever their format.
    date: Option<DateKey>,
}

#[derive(Debug)]
enum CExpr {
    Cond(CCond),
    And(Vec<CExpr>),
    Or(Vec<CExpr>),
    Not(Box<CExpr>),
}

fn escape_ci(op: StrOp, text: &str) -> String {
    let t = regex::escape(text);
    match op {
        StrOp::Contains => t,
        StrOp::StartsWith => format!(r"\A{t}"),
        StrOp::EndsWith => format!(r"{t}\z"),
    }
}

/// Rough evaluation cost, so `and`/`or` test cheap conditions first (the
/// result is the same: conditions have no side effects).
fn cost(e: &CExpr) -> u32 {
    match e {
        CExpr::Cond(c) => 1 + 8 * c.regex.is_some() as u32 + 2 * c.cond.path.has_each() as u32,
        CExpr::And(v) | CExpr::Or(v) => v.iter().map(cost).sum(),
        CExpr::Not(e) => cost(e),
    }
}

fn compile_list(v: &[Expr]) -> Result<Vec<CExpr>, QueryError> {
    let mut out = v.iter().map(compile).collect::<Result<Vec<_>, _>>()?;
    out.sort_by_key(cost);
    Ok(out)
}

fn compile(e: &Expr) -> Result<CExpr, QueryError> {
    Ok(match e {
        Expr::And(v) => CExpr::And(compile_list(v)?),
        Expr::Or(v) => CExpr::Or(compile_list(v)?),
        Expr::Not(e) => CExpr::Not(Box::new(compile(e)?)),
        Expr::Cond(c) => {
            let re = match &c.op {
                Op::Regex { pattern, ci } => Some((pattern.clone(), *ci)),
                Op::Str { op, text, ci: true } => Some((escape_ci(*op, text), true)),
                _ => None,
            };
            let regex = match re {
                Some((p, ci)) => Some(RegexBuilder::new(&p).case_insensitive(ci).build().map_err(
                    |e| QueryError {
                        column: 1,
                        message: format!(
                            "Expresión regular no válida en {}: {}",
                            c.path,
                            e.to_string().lines().last().unwrap_or_default().trim()
                        ),
                    },
                )?),
                None => None,
            };
            CExpr::Cond(CCond {
                cond: c.clone(),
                regex,
                date: match &c.op {
                    Op::Cmp(CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge, Lit::Str(s)) => {
                        date_key(s)
                    }
                    _ => None,
                },
            })
        }
    })
}

fn collect_paths(e: &Expr, need: &mut Need) {
    match e {
        Expr::And(v) | Expr::Or(v) => v.iter().for_each(|e| collect_paths(e, need)),
        Expr::Not(e) => collect_paths(e, need),
        Expr::Cond(c) => need.add(&c.path),
    }
}

/// A compiled filter: `Send + Sync`, shared by all worker threads.
#[derive(Debug)]
pub struct Filter {
    expr: Expr,
    text: String,
    compiled: CExpr,
    need: Need,
    pre: Pre,
    pre_tab: Pre,
}

impl Filter {
    /// Compiles a structured expression.
    pub fn new(expr: Expr) -> Result<Filter, QueryError> {
        check_depth(&expr)?;
        let compiled = compile(&expr)?;
        let mut need = Need::default();
        collect_paths(&expr, &mut need);
        let pre = pre_of(&expr);
        let pre_tab = pre_tab_of(&expr);
        Ok(Filter {
            text: expr.to_string(),
            expr,
            compiled,
            need,
            pre,
            pre_tab,
        })
    }

    /// The filter with column index paths (`.[2]`) turned into the names of
    /// `columns`; `None` when nothing changes.
    pub fn bind_columns(&self, columns: &[String]) -> Option<Filter> {
        let mut changed = false;
        let e = bind_paths(&self.expr, columns, &mut changed);
        if !changed {
            return None;
        }
        Filter::new(e).ok()
    }

    /// Raw-byte check for a CSV / SQL row: false means it cannot match.
    pub fn prefilter_tabular(&self, record: &[u8]) -> bool {
        self.pre_tab.check(record)
    }

    pub(crate) fn need(&self) -> &Need {
        &self.need
    }

    /// Evaluates the filter on a value. `coerce`: CSV / SQL semantics, where
    /// a text and a number compare as numbers when the text is numeric.
    pub(crate) fn eval_value(&self, v: &JVal<'_>, coerce: bool) -> bool {
        eval(&self.compiled, v, coerce)
    }

    /// Parses and compiles a text query.
    pub fn parse(query: &str) -> Result<Filter, QueryError> {
        Filter::new(parse_query(query)?)
    }

    pub fn expr(&self) -> &Expr {
        &self.expr
    }

    /// The query in canonical text form.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Cheap check on the raw bytes: false means the record cannot match.
    /// Records with a backslash always pass: an escape (`"n\u0061me"`) can
    /// spell a literal without containing it verbatim.
    pub fn prefilter(&self, record: &[u8]) -> bool {
        memchr::memchr(b'\\', record).is_some() || self.pre.check(record)
    }

    pub(crate) fn mandatory_literal(&self) -> Option<&Finder<'static>> {
        self.pre.mandatory()
    }

    /// Whether a record matches. `Err` if it is not valid JSON.
    pub fn matches(&self, record: &[u8]) -> Result<bool, InvalidJson> {
        if !self.prefilter(record) {
            return Ok(false);
        }
        self.matches_parsed(record)
    }

    /// Like [`Filter::matches`] without the pre-filter.
    pub(crate) fn matches_parsed(&self, record: &[u8]) -> Result<bool, InvalidJson> {
        let v = parse(record, &self.need)?;
        Ok(eval(&self.compiled, &v, false))
    }
}

fn eval(e: &CExpr, v: &JVal<'_>, co: bool) -> bool {
    match e {
        CExpr::And(x) => x.iter().all(|e| eval(e, v, co)),
        CExpr::Or(x) => x.iter().any(|e| eval(e, v, co)),
        CExpr::Not(e) => !eval(e, v, co),
        CExpr::Cond(c) => eval_cond(c, v, co),
    }
}

/// Text of a scalar for the text functions (`lower(12)` is `"12"`).
fn scalar_text<'a>(v: &'a JVal<'_>) -> Option<Cow<'a, str>> {
    match v {
        JVal::Str(s) => Some(Cow::Borrowed(s.as_ref())),
        JVal::Int(i) => Some(Cow::Owned(i.to_string())),
        JVal::UInt(u) => Some(Cow::Owned(u.to_string())),
        JVal::Float(f) => Some(Cow::Owned(f.to_string())),
        JVal::Bool(b) => Some(Cow::Owned(b.to_string())),
        _ => None,
    }
}

fn lit_val(l: Lit) -> JVal<'static> {
    match l {
        Lit::Null => JVal::Null,
        Lit::Bool(b) => JVal::Bool(b),
        Lit::Int(i) => JVal::Int(i),
        Lit::UInt(u) => JVal::UInt(u),
        Lit::Float(f) => JVal::Float(f),
        Lit::Str(s) => JVal::Str(Cow::Owned(s)),
    }
}

/// Applies a value function; `None` when it does not apply to the value.
pub(crate) fn apply(f: Func, v: &JVal<'_>) -> Option<JVal<'static>> {
    let owned = |s: String| Some(JVal::Str(Cow::Owned(s)));
    match f {
        Func::Value => None,
        Func::Length => length(v).map(|n| JVal::Int(n as i64)),
        Func::Lower => owned(scalar_text(v)?.to_lowercase()),
        Func::Upper => owned(scalar_text(v)?.to_uppercase()),
        Func::Trim => owned(scalar_text(v)?.trim().to_string()),
        Func::Substr(start, len) => {
            let t = scalar_text(v)?;
            let n = t.chars().count() as i64;
            // SQL: positions are 1-based; a start before 1 eats the length.
            let s = start - 1;
            let e = match len {
                Some(l) if l < 0 => return owned(String::new()),
                Some(l) => s.saturating_add(l),
                None => n,
            };
            let (s, e) = (s.clamp(0, n), e.clamp(0, n));
            owned(
                t.chars()
                    .skip(s as usize)
                    .take((e - s).max(0) as usize)
                    .collect(),
            )
        }
        Func::Cast(t) => cast(v, t),
    }
}

fn cast(v: &JVal<'_>, t: TypeName) -> Option<JVal<'static>> {
    let num = |v: &JVal<'_>| -> Option<JVal<'static>> {
        match v {
            JVal::Int(i) => Some(JVal::Int(*i)),
            JVal::UInt(u) => Some(JVal::UInt(*u)),
            JVal::Float(f) => Some(JVal::Float(*f)),
            JVal::Bool(b) => Some(JVal::Int(*b as i64)),
            JVal::Str(s) => parse_number(s.trim()).map(lit_val),
            _ => None,
        }
    };
    match t {
        TypeName::Int => match num(v)? {
            JVal::Float(f) if f.is_finite() && f.abs() < 9.2e18 => {
                Some(JVal::Int(f.trunc() as i64))
            }
            JVal::Float(_) => None,
            x => Some(x),
        },
        TypeName::Float => match num(v)? {
            JVal::Int(i) => Some(JVal::Float(i as f64)),
            JVal::UInt(u) => Some(JVal::Float(u as f64)),
            x => Some(x),
        },
        TypeName::Number => num(v),
        TypeName::String => scalar_text(v).map(|s| JVal::Str(Cow::Owned(s.into_owned()))),
        TypeName::Bool => match v {
            JVal::Bool(b) => Some(JVal::Bool(*b)),
            JVal::Int(i) => Some(JVal::Bool(*i != 0)),
            JVal::UInt(u) => Some(JVal::Bool(*u != 0)),
            JVal::Float(f) => Some(JVal::Bool(*f != 0.0)),
            JVal::Str(s) => match s.trim().to_lowercase().as_str() {
                "true" | "t" | "1" | "yes" | "y" | "si" | "sí" => Some(JVal::Bool(true)),
                "false" | "f" | "0" | "no" | "n" => Some(JVal::Bool(false)),
                _ => None,
            },
            _ => None,
        },
        TypeName::Date => {
            let t = scalar_text(v)?;
            let d = t.get(..10)?;
            crate::records::is_date(d).then(|| JVal::Str(Cow::Owned(d.to_string())))
        }
        TypeName::DateTime => {
            let t = scalar_text(v)?;
            (crate::records::is_datetime(&t) || crate::records::is_date(&t))
                .then(|| JVal::Str(Cow::Owned(t.into_owned())))
        }
        TypeName::Null => matches!(v, JVal::Null).then_some(JVal::Null),
        TypeName::Object | TypeName::Array => None,
    }
}

fn eval_cond(cc: &CCond, root: &JVal<'_>, co: bool) -> bool {
    let c = &cc.cond;
    let mut seen = 0u64;
    match c.op {
        Op::Exists | Op::Missing => {
            let mut found = false;
            if c.quant == Quant::All {
                // all(exists(.a[].b)): every element reached by the prefix has it.
                let (last, prefix) = c
                    .path
                    .0
                    .split_last()
                    .map_or((None, &[][..]), |(l, p)| (Some(l), p));
                let mut all = true;
                root.walk(prefix, &mut |parent| {
                    seen += 1;
                    let mut has = false;
                    match last {
                        Some(l) => {
                            parent.walk(std::slice::from_ref(l), &mut |_| {
                                has = true;
                                false
                            });
                        }
                        None => has = true,
                    }
                    all &= has == (c.op == Op::Exists);
                    all
                });
                return all && seen > 0;
            }
            root.walk(&c.path.0, &mut |_| {
                found = true;
                false
            });
            return found == (c.op == Op::Exists);
        }
        _ => {}
    }
    let mut result = c.quant == Quant::All;
    root.walk(&c.path.0, &mut |val| {
        let t = match c.func {
            Func::Value => test(cc, val, co),
            f => match apply(f, val) {
                Some(v) => test(cc, &v, co),
                None => return true, // e.g. not measurable: not a value for length()
            },
        };
        seen += 1;
        match c.quant {
            Quant::Any if t => {
                result = true;
                false
            }
            Quant::All if !t => {
                result = false;
                false
            }
            _ => true,
        }
    });
    result && seen > 0
}

fn length(v: &JVal<'_>) -> Option<usize> {
    match v {
        JVal::Arr(_, n) | JVal::Obj(_, n) => Some(*n),
        JVal::Str(s) => Some(s.chars().count()),
        _ => None,
    }
}

fn num_cmp(v: &JVal<'_>, l: &Lit) -> Option<Ordering> {
    let as_i128 = |v: &JVal<'_>| match v {
        JVal::Int(i) => Some(*i as i128),
        JVal::UInt(u) => Some(*u as i128),
        _ => None,
    };
    let as_f = |v: &JVal<'_>| match v {
        JVal::Int(i) => Some(*i as f64),
        JVal::UInt(u) => Some(*u as f64),
        JVal::Float(f) => Some(*f),
        _ => None,
    };
    let int = |b: i128| match as_i128(v) {
        Some(a) => Some(a.cmp(&b)),
        None => as_f(v)?.partial_cmp(&(b as f64)),
    };
    match l {
        Lit::Int(b) => int(i128::from(*b)),
        Lit::UInt(b) => int(i128::from(*b)),
        Lit::Float(b) => as_f(v)?.partial_cmp(b),
        _ => None,
    }
}

fn lit_eq(v: &JVal<'_>, l: &Lit, co: bool) -> bool {
    match (v, l) {
        (JVal::Null, Lit::Null) => true,
        (JVal::Bool(a), Lit::Bool(b)) => a == b,
        (JVal::Str(a), Lit::Str(b)) => a == b,
        (_, Lit::Int(_) | Lit::UInt(_) | Lit::Float(_)) if !co || !matches!(v, JVal::Str(_)) => {
            num_cmp(v, l) == Some(Ordering::Equal)
        }
        _ if co => coerced(v, l) == Some(Ordering::Equal),
        _ => false,
    }
}

/// CSV / SQL: a text and a number (or bool) compare by value when the text
/// is one; an empty text equals null.
fn coerced(v: &JVal<'_>, l: &Lit) -> Option<Ordering> {
    let as_bool = |s: &str| match s.trim().to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    };
    match (v, l) {
        (JVal::Str(a), Lit::Int(_) | Lit::UInt(_) | Lit::Float(_)) => {
            num_cmp(&lit_val(parse_number(a.trim())?), l)
        }
        (JVal::Int(_) | JVal::UInt(_) | JVal::Float(_), Lit::Str(b)) => {
            num_cmp(v, &parse_number(b.trim())?)
        }
        (JVal::Bool(a), Lit::Str(b)) => (*a == as_bool(b)?).then_some(Ordering::Equal),
        (JVal::Str(a), Lit::Bool(b)) => (as_bool(a)? == *b).then_some(Ordering::Equal),
        (JVal::Null, Lit::Str(b)) if b.is_empty() => Some(Ordering::Equal),
        _ => None,
    }
}

fn test(cc: &CCond, v: &JVal<'_>, co: bool) -> bool {
    match &cc.cond.op {
        Op::Cmp(CmpOp::Eq, l) => lit_eq(v, l, co),
        Op::Cmp(CmpOp::Ne, l) => !lit_eq(v, l, co),
        Op::Cmp(op, l) => {
            let ord = match (v, l) {
                (JVal::Str(a), Lit::Str(b)) => match cc.date {
                    None => Some(a.as_ref().cmp(b.as_str())),
                    Some(d) => match date_key(a) {
                        Some(k) => Some(k.order(d)),
                        // `2024-05`, `2024-05-30 10:00 CEST`: the text order is right.
                        None if iso_like(a) && iso_like(b) => Some(a.as_ref().cmp(b.as_str())),
                        // Not a date (or empty): neither before nor after.
                        None => None,
                    },
                },
                (JVal::Str(_), _) | (_, Lit::Str(_)) if co => coerced(v, l),
                _ => num_cmp(v, l),
            };
            match (ord, op) {
                (Some(o), CmpOp::Gt) => o == Ordering::Greater,
                (Some(o), CmpOp::Ge) => o != Ordering::Less,
                (Some(o), CmpOp::Lt) => o == Ordering::Less,
                (Some(o), CmpOp::Le) => o != Ordering::Greater,
                _ => false,
            }
        }
        Op::Str { op, text, ci } => {
            let JVal::Str(s) = v else { return false };
            if *ci {
                return cc.regex.as_ref().is_some_and(|r| r.is_match(s));
            }
            match op {
                StrOp::Contains => s.contains(text.as_str()),
                StrOp::StartsWith => s.starts_with(text.as_str()),
                StrOp::EndsWith => s.ends_with(text.as_str()),
            }
        }
        Op::Regex { .. } => match v {
            JVal::Str(s) => cc.regex.as_ref().is_some_and(|r| r.is_match(s)),
            _ => false,
        },
        Op::Is(t) => match t {
            TypeName::Null => matches!(v, JVal::Null),
            TypeName::Bool => matches!(v, JVal::Bool(_)),
            TypeName::Number => matches!(v, JVal::Int(_) | JVal::UInt(_) | JVal::Float(_)),
            TypeName::Int => matches!(v, JVal::Int(_) | JVal::UInt(_)),
            TypeName::Float => matches!(v, JVal::Float(_)),
            TypeName::String => matches!(v, JVal::Str(_)),
            TypeName::Object => matches!(v, JVal::Obj(..)),
            TypeName::Array => matches!(v, JVal::Arr(..)),
            TypeName::Date => matches!(v, JVal::Str(s) if crate::records::is_date(s)),
            TypeName::DateTime => matches!(v, JVal::Str(s) if crate::records::is_datetime(s)),
        },
        Op::In(ls) => ls.iter().any(|l| lit_eq(v, l, co)),
        Op::Exists | Op::Missing => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(q: &str, rec: &str) -> bool {
        let f = Filter::parse(q).unwrap_or_else(|e| panic!("{q}: {e}"));
        let full = f.matches_parsed(rec.as_bytes()).unwrap();
        // The pre-filter must never reject a real match.
        assert_eq!(
            f.matches(rec.as_bytes()).unwrap(),
            full,
            "prefilter disagrees: {q} on {rec}"
        );
        full
    }

    const R: &str = r#"{"name":"Ana María","age":31,"big":12345678901234567,"score":7.5,"ok":true,"none":null,
        "email":"ana@x.es","tags":["a","b","c"],"users":[{"age":20,"city":"Bcn"},{"age":40,"city":"Madrid"}],
        "address":{"city":"Barcelona","zip":"08001"},"empty":[],"esc":"Jos\u00e9 \"Pepe\""}"#;

    #[test]
    fn comparisons() {
        assert!(m(".age == 31", R));
        assert!(m(".age == 31.0", R));
        assert!(!m(".age != 31", R));
        assert!(m(".age > 30 and .age <= 31", R));
        assert!(!m(".age > 31", R));
        assert!(m(".big == 12345678901234567", R));
        assert!(!m(".big == 12345678901234568", R));
        assert!(m(".score >= 7.5 and .score < 8", R));
        assert!(m(".ok == true and .none == null", R));
        assert!(m(".none != 1", R));
        assert!(!m(".nope != 1", R));
        assert!(m(".name > \"Ana\" and .name < \"B\"", R));
        assert!(!m(".age == \"31\"", R));
        assert!(m(".address.zip == \"08001\"", R));
    }

    #[test]
    fn dates_compare_by_value_in_any_format() {
        // Day first: as text, "02/01/2025" sorts before "31/05/2024".
        assert!(!m(".f < \"31/05/2024\"", r#"{"f":"02/01/2025"}"#));
        assert!(m(".f > \"31/05/2024\"", r#"{"f":"02/01/2025"}"#));
        assert!(m(".f < \"01/02/2024\"", r#"{"f":"31/01/2024"}"#));
        assert!(m(".f <= \"1/2/2024\"", r#"{"f":"01/02/2024"}"#));
        assert!(m(".f < \"31/05/24\"", r#"{"f":"30/05/2024"}"#));
        assert!(m(".f < \"01/01/2025\"", r#"{"f":"12/31/2024"}"#));
        // Before 1970, in the usual ways a birth date is stored.
        for (v, before) in [
            ("30/11/1950", true),
            ("1950-11-30", true),
            ("1923-07-15 00:00:00", true),
            ("31/01/1949", true),
            ("01/12/1950", false),
            ("02/12/1950", false),
            ("1950-12-01T00:00:00", false),
            ("01/01/1987", false),
        ] {
            let rec = format!(r#"{{"f":"{v}"}}"#);
            assert_eq!(m(".f < \"01/12/1950\"", &rec), before, "{v}");
        }
        // The value and the filter written differently.
        assert!(m(".f < \"31/05/2024\"", r#"{"f":"2024-05-30"}"#));
        assert!(!m(".f < \"31/05/2024\"", r#"{"f":"2024-06-01T00:00:00Z"}"#));
        assert!(m(".f < \"2024-5-31\"", r#"{"f":"2024-05-09"}"#));
        assert!(m(
            ".f < \"2024-05-31 9:30\"",
            r#"{"f":"31.05.2024 09:29:59"}"#
        ));
        assert!(m(
            ".f < \"2024-05-31 12:30\"",
            r#"{"f":"31/05/2024 12:15 AM"}"#
        ));
        // Not a date: never before nor after one.
        for v in ["", "N/A", "31/02/2024", "10.1.2.3", "ref 01/01/2020"] {
            let rec = format!(r#"{{"f":"{v}"}}"#);
            assert!(!m(".f < \"31/05/2024\"", &rec), "{v}");
            assert!(!m(".f >= \"31/05/2024\"", &rec), "{v}");
        }
        assert!(!m(".f < \"2024-05-31\"", r#"{"f":null}"#));
        // ISO texts that are not read whole keep their text order.
        for v in [
            "2024-05",
            "2024",
            "0000-00-00",
            "2024-05-30T10",
            "2024-05-30 10:00:00 +0200 CEST",
            "2024-05-30T10:00:00+02:00[Europe/Madrid]",
        ] {
            let rec = format!(r#"{{"f":"{v}"}}"#);
            assert!(m(".f < \"2024-05-31\"", &rec), "{v}");
            assert!(!m(".f >= \"2024-05-31\"", &rec), "{v}");
        }
        assert!(m(".f >= \"2024-05-31\"", r#"{"f":"2024-05-31T24:00:00"}"#));
        // Two-digit years: 30-99 is 19xx.
        assert!(!m(".f < \"01/12/50\"", r#"{"f":"15/07/1987"}"#));
        assert!(m(".f < \"01/12/50\"", r#"{"f":"30/11/1950"}"#));
        assert!(m(".f < \"01/12/1950\"", r#"{"f":"15/07/49"}"#));
        assert!(!m(".f < \"01/12/1950\"", r#"{"f":"15/07/29"}"#));
        // Zones: by instant when both say it, else as written.
        assert!(m(
            ".f < \"2024-05-31T10:00:00Z\"",
            r#"{"f":"2024-05-31T11:30:00+02:00"}"#
        ));
        assert!(m(
            ".f < \"2024-06-01\"",
            r#"{"f":"2024-05-31T23:00:00-05:00"}"#
        ));
        // Same as before for ISO dates and for texts that are not dates.
        assert!(m(".f >= \"2024-05-31\"", r#"{"f":"2024-05-31T08:00:00"}"#));
        assert!(m(".f < \"2024-06\"", r#"{"f":"2024-05-31"}"#));
        assert!(m(".f < \"b\"", r#"{"f":"a"}"#));
        assert!(m(".f < \"1.10.2\"", r#"{"f":"1.10.1"}"#));
    }

    #[test]
    fn integers_beyond_i64_compare_exactly() {
        let r = r#"{"u":18446744073709551615,"v":18446744073709551614,"i":-9223372036854775808}"#;
        assert!(m(".u == 18446744073709551615", r));
        assert!(!m(".u == 18446744073709551614", r));
        assert!(m(".u != 18446744073709551614", r));
        assert!(m(".u > 18446744073709551614", r));
        assert!(!m(".v > 18446744073709551614", r));
        assert!(m(
            ".v >= 18446744073709551614 and .v < 18446744073709551615",
            r
        ));
        assert!(m(".u in [1, 18446744073709551615]", r));
        assert!(m(
            ".i < 18446744073709551615 and .i == -9223372036854775808",
            r
        ));
        assert!(m(".u > 9223372036854775807", r));
        assert!(m(".u > 1.0", r));
    }

    #[test]
    fn strings_and_regex() {
        assert!(m(".name contains \"María\"", R));
        assert!(m(".name icontains \"maría\"", R));
        assert!(m(".name startswith \"Ana\" and .name endswith \"ía\"", R));
        assert!(m(".name istartswith \"ANA\"", R));
        assert!(!m(".name iendswith \"ana\"", R));
        assert!(m(".name ~ \"^Ana\\s\"", R));
        assert!(m(".name ~* \"^ana\"", R));
        assert!(!m(".name ~ \"^ana\"", R));
        assert!(m(".esc == \"José \\\"Pepe\\\"\"", R));
        assert!(m(".esc contains \"José\"", R));
        assert!(!m(".age contains \"3\"", R));
    }

    #[test]
    fn structure() {
        assert!(m("exists(.email) and missing(.phone)", R));
        assert!(!m("exists(.phone)", R));
        assert!(m("exists(.none)", R));
        assert!(m(".users[].age >= 30", R));
        assert!(!m("all(.users[].age >= 30)", R));
        assert!(m("all(.users[].age >= 20)", R));
        assert!(!m("all(.empty[] == 1)", R));
        assert!(m(
            ".users[1].city == \"Madrid\" and .users[-1].age == 40",
            R
        ));
        assert!(m(
            "length(.tags) == 3 and length(.name) == 9 and length(.address) == 2",
            R
        ));
        assert!(m("length(.empty) == 0", R));
        assert!(m(".tags[] == \"b\"", R));
        assert!(m(".tags[] in [\"z\", \"c\"]", R));
        assert!(m(".age is int and .age is number and .score is float and .tags is array and .address is object", R));
        assert!(m(". is object", R));
        assert!(m("not (.age < 30 or .name ~ \"^Z\")", R));
        assert!(m("all(exists(.users[].city))", R));
        assert!(!m("all(exists(.users[].zip))", R));
        assert!(m("any(.users[].city == \"Bcn\")", R));
        assert!(m(".[\"address\"].city == \"Barcelona\"", R));
    }

    #[test]
    fn prefilter_rejects_without_parsing() {
        let f = Filter::parse(".name == \"Ana\" and exists(.email)").unwrap();
        assert!(!f.prefilter(b"{\"name\":\"Luis\",\"email\":1}"));
        assert!(f.prefilter(b"{\"name\":\"Ana\",\"email\":1}"));
        // Non-ASCII literals are never used (writers may escape them).
        let f = Filter::parse(".n == \"José\"").unwrap();
        assert!(f.matches(br#"{"n":"Jos\u00e9"}"#).unwrap());
        let f = Filter::parse(".a == 1 or .b == \"x\"").unwrap();
        assert!(f.prefilter(b"{\"a\":1}"));
        assert!(f.mandatory_literal().is_none());
        let f = Filter::parse(".a.b == \"long literal\" and .c == 1").unwrap();
        assert_eq!(f.mandatory_literal().unwrap().needle(), b"\"long literal\"");
        assert!(f.matches(b"{oops").is_ok()); // rejected by the pre-filter, no parse
        assert!(Filter::parse(".a == 1")
            .unwrap()
            .matches(b"{\"a\":1,}")
            .is_err());
    }

    #[test]
    fn escaped_keys_and_values_are_not_rejected_by_the_prefilter() {
        for (q, rec) in [
            (".name == \"Ana\"", r#"{"n\u0061me":"Ana"}"#),
            (".name == \"Ana\"", r#"{"name":"\u0041na"}"#),
            (".name contains \"na\"", r#"{"name":"A\u006ea"}"#),
            (".path startswith \"a/b\"", r#"{"path":"a\/b"}"#),
            (".a.b == true", r#"{"\u0061":{"b":true}}"#),
        ] {
            let f = Filter::parse(q).unwrap();
            assert!(f.prefilter(rec.as_bytes()), "{q} on {rec}");
            assert!(f.matches(rec.as_bytes()).unwrap(), "{q} on {rec}");
        }
        // Without a backslash the literal check still rejects.
        assert!(!Filter::parse(".name == \"Ana\"")
            .unwrap()
            .prefilter(br#"{"nombre":"Ana"}"#));
    }
}
