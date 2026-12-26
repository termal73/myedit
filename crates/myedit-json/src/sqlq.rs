//! Queries in SQL syntax, compiled to the same filter AST ([`Expr`]) and
//! evaluator as the native query language, plus a [`Plan`] for what SQL
//! adds (columns, ORDER BY, LIMIT/OFFSET, GROUP BY and aggregates).
//!
//! ```text
//! edad > 30 AND ciudad = 'Madrid'
//! SELECT nombre, edad FROM clientes WHERE edad BETWEEN 18 AND 65 ORDER BY edad DESC LIMIT 10
//! SELECT ciudad, COUNT(*), AVG(edad) FROM t WHERE nombre LIKE 'A%' GROUP BY ciudad ORDER BY 2 DESC
//! SELECT * WHERE lower(email) LIKE '%@gmail.com' AND user.address.city IS NOT NULL
//! ```
//!
//! * Operators: `= != <> < <= > >=`, `AND OR NOT`, parentheses, `IN (…)`,
//!   `BETWEEN … AND …`, `LIKE` / `ILIKE` (`%`, `_`, `\` escapes),
//!   `IS [NOT] NULL`, `REGEXP` / `RLIKE`, `IS <type>`.
//! * Functions: `lower upper trim length substr/substring CAST(x AS type)`,
//!   and `exists(col)` / `missing(col)`.
//! * Identifiers: bare (letters with accents, digits, `_`), `"quoted"`,
//!   `` `quoted` ``; JSON paths `a.b[0].c`, `items[]`. A leading
//!   `tabla.` equal to the FROM table is ignored.
//! * `FROM` picks the table of a SQL dump; for JSON / CSV it is ignored.
//! * `LIKE` is case-sensitive, `ILIKE` is not.

use std::sync::Arc;

use crate::eval::Filter;
use crate::plan::{path_label, Agg, AggFunc, Aggregate, Column, OrderKey, Plan};
use crate::query::{
    check_depth, parse_number, CmpOp, Cond, Expr, Func, Lit, Op, Path, Quant, QueryError, Seg,
    StrOp, TypeName, MAX_QUERY_DEPTH,
};

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Ident(String, bool),
    Str(String, bool),
    Num(Lit),
    Op(&'static str),
    End,
}

fn describe(t: &Tok) -> String {
    match t {
        Tok::Ident(w, _) => format!("«{w}»"),
        Tok::Str(s, _) => format!("el texto '{s}'"),
        Tok::Num(n) => format!("el número {n}"),
        Tok::Op(o) => format!("«{o}»"),
        Tok::End => "el final de la consulta".into(),
    }
}

fn err_at(s: &str, byte: usize, msg: impl Into<String>) -> QueryError {
    QueryError {
        column: s[..byte.min(s.len())].chars().count() + 1,
        message: msg.into(),
    }
}

fn ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$' || c == '@'
}

fn lex(s: &str) -> Result<Vec<(usize, Tok)>, QueryError> {
    let mut out = Vec::new();
    let b = s;
    let mut i = 0;
    while i < b.len() {
        let c = b[i..].chars().next().unwrap();
        if c.is_whitespace() {
            i += c.len_utf8();
            continue;
        }
        let at = i;
        // Comments.
        if b[i..].starts_with("--") {
            i = b[i..].find('\n').map_or(b.len(), |j| i + j);
            continue;
        }
        let rest = &b[i..];
        if let Some(op) = ["<>", "!=", "<=", ">=", "==", "||"]
            .iter()
            .find(|o| rest.starts_with(**o))
        {
            i += 2;
            out.push((at, Tok::Op(op)));
            continue;
        }
        match c {
            '=' | '<' | '>' | '(' | ')' | ',' | '*' | '.' | '[' | ']' | ';' | '-' | '+' => {
                // A number with a leading sign or dot.
                let num_start = (c == '-' || c == '+' || c == '.')
                    && rest[1..].starts_with(|x: char| x.is_ascii_digit())
                    && !matches!(
                        out.last(),
                        Some((
                            _,
                            Tok::Ident(..) | Tok::Num(_) | Tok::Str(..) | Tok::Op(")" | "]")
                        ))
                    );
                if !num_start || c == '.' && matches!(out.last(), Some((_, Tok::Ident(..)))) {
                    i += 1;
                    let op: &'static str = match c {
                        '=' => "=",
                        '<' => "<",
                        '>' => ">",
                        '(' => "(",
                        ')' => ")",
                        ',' => ",",
                        '*' => "*",
                        '.' => ".",
                        '[' => "[",
                        ']' => "]",
                        ';' => ";",
                        '-' => "-",
                        _ => "+",
                    };
                    out.push((at, Tok::Op(op)));
                    continue;
                }
                let (n, len) = number(s, i)?;
                i += len;
                out.push((at, Tok::Num(n)));
            }
            '0'..='9' => {
                let (n, len) = number(s, i)?;
                i += len;
                out.push((at, Tok::Num(n)));
            }
            '\'' | '"' | '`' => {
                let q = c;
                let mut j = i + 1;
                let mut v = String::new();
                loop {
                    let Some(x) = b[j..].chars().next() else {
                        return Err(err_at(
                            s,
                            at,
                            "Texto o nombre sin cerrar: falta la comilla final",
                        ));
                    };
                    j += x.len_utf8();
                    if x == q {
                        if b[j..].starts_with(q) {
                            v.push(q);
                            j += q.len_utf8();
                            continue;
                        }
                        break;
                    }
                    v.push(x);
                }
                i = j;
                out.push((
                    at,
                    if q == '\'' {
                        Tok::Str(v, false)
                    } else {
                        Tok::Ident(v, true)
                    },
                ));
            }
            c if ident_char(c) => {
                let mut j = i;
                while let Some(x) = b[j..].chars().next() {
                    if ident_char(x) {
                        j += x.len_utf8();
                    } else {
                        break;
                    }
                }
                out.push((at, Tok::Ident(b[i..j].to_string(), false)));
                i = j;
            }
            other => return Err(err_at(s, at, format!("Carácter inesperado «{other}»"))),
        }
    }
    out.push((s.len(), Tok::End));
    Ok(out)
}

fn number(s: &str, i: usize) -> Result<(Lit, usize), QueryError> {
    let b = s.as_bytes();
    let mut j = i;
    if j < b.len() && (b[j] == b'-' || b[j] == b'+') {
        j += 1;
    }
    while j < b.len() && (b[j].is_ascii_digit() || b[j] == b'.') {
        j += 1;
    }
    if j < b.len() && (b[j] == b'e' || b[j] == b'E') {
        let k = j + 1;
        let k = if k < b.len() && (b[k] == b'-' || b[k] == b'+') {
            k + 1
        } else {
            k
        };
        if k < b.len() && b[k].is_ascii_digit() {
            j = k;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
        }
    }
    let t = &s[i..j];
    let t2 = t.strip_prefix('+').unwrap_or(t);
    let t3 = if t2.starts_with('.') {
        format!("0{t2}")
    } else if t2.starts_with("-.") {
        format!("-0{}", &t2[1..])
    } else {
        t2.to_string()
    };
    parse_number(&t3)
        .map(|n| (n, j - i))
        .ok_or_else(|| err_at(s, i, format!("Número no válido «{t}»")))
}

/// One item of the SELECT list.
#[derive(Clone, Debug, PartialEq)]
pub enum SelectItem {
    Column(Column),
    Agg(Agg),
}

/// A parsed SQL query.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SqlQuery {
    /// `SELECT` items (empty: `*` or no SELECT).
    pub select: Vec<SelectItem>,
    pub table: Option<String>,
    pub where_: Option<Expr>,
    pub group: Vec<Column>,
    /// ORDER BY: expression, direction; or a 1-based output position.
    pub order: Vec<(Column, bool, Option<usize>)>,
    pub limit: Option<u64>,
    pub offset: u64,
}

impl SqlQuery {
    /// Only a filter (no columns, order, limit or grouping).
    pub fn is_where_only(&self) -> bool {
        self.select.is_empty()
            && self.group.is_empty()
            && self.order.is_empty()
            && self.limit.is_none()
            && self.offset == 0
    }

    /// The plan to run (the WHERE compiled with the shared evaluator).
    pub fn plan(&self) -> Result<Plan, QueryError> {
        let filter = match &self.where_ {
            Some(e) => Some(Arc::new(Filter::new(e.clone())?)),
            None => None,
        };
        let has_agg = self.select.iter().any(|s| matches!(s, SelectItem::Agg(_)));
        let mut plan = Plan {
            filter,
            limit: self.limit,
            offset: self.offset,
            table: self.table.clone(),
            ..Plan::default()
        };
        if has_agg || !self.group.is_empty() {
            let mut aggs = Vec::new();
            let mut outputs: Vec<(String, Option<Path>, Func)> = Vec::new();
            // Group columns come first in the output, in GROUP BY order.
            for g in &self.group {
                outputs.push((g.label.clone(), Some(g.path.clone()), g.func));
            }
            for s in &self.select {
                match s {
                    SelectItem::Agg(a) => aggs.push(a.clone()),
                    SelectItem::Column(c) => {
                        if !self
                            .group
                            .iter()
                            .any(|g| g.path == c.path && g.func == c.func)
                        {
                            return Err(QueryError {
                                column: 1,
                                message: format!("La columna «{}» debe estar en GROUP BY o dentro de una función de agregado (COUNT, SUM, MIN, MAX, AVG)", c.label),
                            });
                        }
                    }
                }
            }
            for a in &aggs {
                outputs.push((a.label.clone(), None, Func::Value));
            }
            for (c, desc, pos) in &self.order {
                let idx = match pos {
                    Some(p) if *p >= 1 && *p <= outputs.len() => *p - 1,
                    Some(p) => {
                        return Err(QueryError {
                            column: 1,
                            message: format!("ORDER BY {p}: la consulta tiene {} columnas", outputs.len()),
                        })
                    }
                    None => outputs
                        .iter()
                        .position(|(l, p, f)| p.as_ref() == Some(&c.path) && *f == c.func || (c.func == Func::Value && c.path.0.len() == 1 && *l == c.label))
                        .ok_or_else(|| QueryError {
                            column: 1,
                            message: format!("ORDER BY «{}»: en una consulta agrupada solo se puede ordenar por columnas del resultado", c.label),
                        })?,
                };
                plan.order.push(OrderKey {
                    path: c.path.clone(),
                    func: c.func,
                    desc: *desc,
                    output: Some(idx),
                });
            }
            plan.aggregate = Some(Aggregate {
                group: self.group.clone(),
                aggs,
            });
            return Ok(plan);
        }
        plan.columns = self
            .select
            .iter()
            .filter_map(|s| match s {
                SelectItem::Column(c) => Some(c.clone()),
                SelectItem::Agg(_) => None,
            })
            .collect();
        for (c, desc, pos) in &self.order {
            let c = match pos {
                Some(p) => plan.columns.get(p - 1).cloned().ok_or_else(|| QueryError {
                    column: 1,
                    message: format!("ORDER BY {p}: no hay columna {p} en el SELECT"),
                })?,
                None => plan
                    .columns
                    .iter()
                    .find(|x| c.func == Func::Value && c.path.0.len() == 1 && x.label == c.label)
                    .cloned()
                    .unwrap_or_else(|| c.clone()),
            };
            plan.order.push(OrderKey {
                path: c.path,
                func: c.func,
                desc: *desc,
                output: None,
            });
        }
        Ok(plan)
    }
}

struct P<'a> {
    s: &'a str,
    toks: Vec<(usize, Tok)>,
    i: usize,
    depth: usize,
    table: Option<String>,
}

const KEYWORDS: &[&str] = &[
    "select", "from", "where", "group", "order", "by", "limit", "offset", "and", "or", "not", "in",
    "between", "like", "ilike", "is", "null", "regexp", "rlike", "asc", "desc", "as", "having",
];

impl<'a> P<'a> {
    fn tok(&self) -> &Tok {
        &self.toks[self.i].1
    }

    fn at(&self) -> usize {
        self.toks[self.i].0
    }

    fn bump(&mut self) -> Tok {
        let t = self.toks[self.i].1.clone();
        if self.i + 1 < self.toks.len() {
            self.i += 1;
        }
        t
    }

    fn err(&self, msg: impl Into<String>) -> QueryError {
        err_at(self.s, self.at(), msg)
    }

    fn unexpected(&self, wanted: &str) -> QueryError {
        self.err(format!(
            "Se esperaba {wanted} y se encontró {}",
            describe(self.tok())
        ))
    }

    fn kw(&self, w: &str) -> bool {
        matches!(self.tok(), Tok::Ident(x, false) if x.eq_ignore_ascii_case(w))
    }

    fn kw_at(&self, k: usize, w: &str) -> bool {
        matches!(self.toks.get(self.i + k).map(|t| &t.1), Some(Tok::Ident(x, false)) if x.eq_ignore_ascii_case(w))
    }

    fn eat_kw(&mut self, w: &str) -> bool {
        if self.kw(w) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn is_op(&self, o: &str) -> bool {
        matches!(self.tok(), Tok::Op(x) if *x == o)
    }

    fn expect_op(&mut self, o: &str, what: &str) -> Result<(), QueryError> {
        if self.is_op(o) {
            self.bump();
            Ok(())
        } else {
            Err(self.unexpected(what))
        }
    }

    fn query(&mut self) -> Result<SqlQuery, QueryError> {
        let mut q = SqlQuery::default();
        if self.eat_kw("select") {
            if self.is_op("*") {
                self.bump();
            } else {
                loop {
                    q.select.push(self.select_item()?);
                    if self.is_op(",") {
                        self.bump();
                    } else {
                        break;
                    }
                }
            }
            if self.eat_kw("from") {
                match self.bump() {
                    Tok::Ident(t, _) => {
                        let mut name = t;
                        // schema.table
                        while self.is_op(".") {
                            self.bump();
                            match self.bump() {
                                Tok::Ident(t, _) => name = t,
                                _ => return Err(self.unexpected("el nombre de la tabla")),
                            }
                        }
                        q.table = Some(name.clone());
                        self.table = Some(name);
                    }
                    _ => {
                        self.i -= 1;
                        return Err(self.unexpected("el nombre de la tabla después de FROM"));
                    }
                }
            }
            if self.eat_kw("where") {
                q.where_ = Some(self.or()?);
            }
        } else {
            self.eat_kw("where");
            if !matches!(self.tok(), Tok::End)
                && !self.kw("order")
                && !self.kw("limit")
                && !self.kw("group")
            {
                q.where_ = Some(self.or()?);
            }
        }
        // Columns of the SELECT list can be qualified with the table only
        // once FROM is known: re-strip them.
        if let Some(t) = &self.table {
            for s in &mut q.select {
                match s {
                    SelectItem::Column(c) => strip_table(&mut c.path, t),
                    SelectItem::Agg(a) => {
                        if let Some(p) = &mut a.path {
                            strip_table(p, t)
                        }
                    }
                }
            }
        }
        if self.kw("group") && self.kw_at(1, "by") {
            self.bump();
            self.bump();
            loop {
                q.group.push(self.column_expr()?);
                if self.is_op(",") {
                    self.bump();
                } else {
                    break;
                }
            }
        }
        if self.kw("having") {
            return Err(self.err("HAVING no está soportado; filtra con WHERE"));
        }
        if self.kw("order") && self.kw_at(1, "by") {
            self.bump();
            self.bump();
            loop {
                let (c, pos) = match self.tok().clone() {
                    Tok::Num(Lit::Int(n)) if n >= 1 => {
                        self.bump();
                        (
                            Column {
                                label: n.to_string(),
                                path: Path::default(),
                                func: Func::Value,
                            },
                            Some(n as usize),
                        )
                    }
                    _ => {
                        // An aggregate in ORDER BY refers to the same output.
                        if let Some(a) = self.try_agg()? {
                            let pos = q
                                .select
                                .iter()
                                .position(|s| matches!(s, SelectItem::Agg(x) if x.func == a.func && x.path == a.path));
                            let Some(p) = pos else {
                                return Err(self.err(format!(
                                    "ORDER BY {}: la función debe aparecer en el SELECT",
                                    a.label
                                )));
                            };
                            let n_group = q.group.len();
                            let aggs_before = q.select[..p]
                                .iter()
                                .filter(|s| matches!(s, SelectItem::Agg(_)))
                                .count();
                            (
                                Column {
                                    label: a.label,
                                    path: Path::default(),
                                    func: Func::Value,
                                },
                                Some(n_group + aggs_before + 1),
                            )
                        } else {
                            (self.column_expr()?, None)
                        }
                    }
                };
                let desc = if self.eat_kw("desc") {
                    true
                } else {
                    self.eat_kw("asc");
                    false
                };
                q.order.push((c, desc, pos));
                if self.is_op(",") {
                    self.bump();
                } else {
                    break;
                }
            }
        }
        if self.eat_kw("limit") {
            let a = self.count("un número después de LIMIT")?;
            if self.is_op(",") {
                // MySQL: LIMIT offset, count
                self.bump();
                q.offset = a;
                q.limit = Some(self.count("un número")?);
            } else {
                q.limit = Some(a);
            }
            if self.eat_kw("offset") {
                q.offset = self.count("un número después de OFFSET")?;
            }
        } else if self.eat_kw("offset") {
            q.offset = self.count("un número después de OFFSET")?;
        }
        if self.is_op(";") {
            self.bump();
        }
        if !matches!(self.tok(), Tok::End) {
            return Err(self.err(format!(
                "Sobra {} al final; ¿falta AND u OR?",
                describe(self.tok())
            )));
        }
        Ok(q)
    }

    fn count(&mut self, what: &str) -> Result<u64, QueryError> {
        match self.tok().clone() {
            Tok::Num(Lit::Int(n)) if n >= 0 => {
                self.bump();
                Ok(n as u64)
            }
            _ => Err(self.unexpected(what)),
        }
    }

    fn try_agg(&mut self) -> Result<Option<Agg>, QueryError> {
        let f = match self.tok() {
            Tok::Ident(w, false) => match w.to_ascii_lowercase().as_str() {
                "count" => AggFunc::Count,
                "sum" => AggFunc::Sum,
                "min" => AggFunc::Min,
                "max" => AggFunc::Max,
                "avg" => AggFunc::Avg,
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        if !matches!(self.toks.get(self.i + 1).map(|t| &t.1), Some(Tok::Op("("))) {
            return Ok(None);
        }
        self.bump();
        self.bump();
        let path = if self.is_op("*") {
            if f != AggFunc::Count {
                return Err(self.err("Solo COUNT admite «*»"));
            }
            self.bump();
            None
        } else {
            Some(self.path()?)
        };
        self.expect_op(")", "«)»")?;
        let label = match &path {
            None => "count(*)".to_string(),
            Some(p) => format!("{}({})", f.word(), sql_path(p)),
        };
        Ok(Some(Agg {
            label,
            func: f,
            path,
        }))
    }

    fn select_item(&mut self) -> Result<SelectItem, QueryError> {
        let mut item = match self.try_agg()? {
            Some(a) => SelectItem::Agg(a),
            None => SelectItem::Column(self.column_expr()?),
        };
        let alias = if self.eat_kw("as") {
            match self.bump() {
                Tok::Ident(a, _) | Tok::Str(a, _) => Some(a),
                _ => {
                    self.i -= 1;
                    return Err(self.unexpected("un alias después de AS"));
                }
            }
        } else {
            match self.tok().clone() {
                Tok::Ident(a, q) if q || !KEYWORDS.contains(&a.to_ascii_lowercase().as_str()) => {
                    self.bump();
                    Some(a)
                }
                _ => None,
            }
        };
        if let Some(a) = alias {
            match &mut item {
                SelectItem::Agg(x) => x.label = a,
                SelectItem::Column(c) => c.label = a,
            }
        }
        Ok(item)
    }

    /// A column, maybe inside lower/upper/trim/length/substr/CAST.
    fn column_expr(&mut self) -> Result<Column, QueryError> {
        let (func, path) = self.func_path()?;
        let label = match func {
            Func::Value => path_label(&path),
            f => f.wrap(&sql_path(&path)),
        };
        Ok(Column { label, path, func })
    }

    fn func_path(&mut self) -> Result<(Func, Path), QueryError> {
        let name = match self.tok() {
            Tok::Ident(w, false)
                if matches!(self.toks.get(self.i + 1).map(|t| &t.1), Some(Tok::Op("("))) =>
            {
                w.to_ascii_lowercase()
            }
            _ => return Ok((Func::Value, self.path()?)),
        };
        let simple = match name.as_str() {
            "lower" | "lcase" => Some(Func::Lower),
            "upper" | "ucase" => Some(Func::Upper),
            "trim" => Some(Func::Trim),
            "length" | "len" | "char_length" | "character_length" => Some(Func::Length),
            _ => None,
        };
        if let Some(f) = simple {
            self.bump();
            self.bump();
            let p = self.path()?;
            self.expect_op(")", "«)»")?;
            return Ok((f, p));
        }
        match name.as_str() {
            "substr" | "substring" => {
                self.bump();
                self.bump();
                let p = self.path()?;
                let from_kw = self.eat_kw("from");
                if !from_kw {
                    self.expect_op(",", "«,» y la posición inicial")?;
                }
                let start = self.int()?;
                let len = if self.is_op(",") || self.kw("for") {
                    self.bump();
                    Some(self.int()?)
                } else {
                    None
                };
                self.expect_op(")", "«)»")?;
                Ok((Func::Substr(start, len), p))
            }
            "cast" => {
                self.bump();
                self.bump();
                let p = self.path()?;
                if !self.eat_kw("as") {
                    return Err(self.unexpected("AS y un tipo, por ejemplo CAST(edad AS INT)"));
                }
                let t = match self.bump() {
                    Tok::Ident(w, _) => sql_type(&w),
                    _ => None,
                };
                let Some(t) = t else {
                    self.i -= 1;
                    return Err(self.unexpected("un tipo: INT, DECIMAL, TEXT, BOOL, DATE o DATETIME"));
                };
                // DECIMAL(10,2), VARCHAR(20)…
                if self.is_op("(") {
                    while !self.is_op(")") && !matches!(self.tok(), Tok::End) {
                        self.bump();
                    }
                    self.expect_op(")", "«)»")?;
                }
                self.expect_op(")", "«)»")?;
                Ok((Func::Cast(t), p))
            }
            _ => Err(self.err(format!("Función desconocida «{name}»: se admiten lower, upper, trim, length, substr, cast, exists, missing y COUNT/SUM/MIN/MAX/AVG"))),
        }
    }

    fn int(&mut self) -> Result<i64, QueryError> {
        match self.tok().clone() {
            Tok::Num(Lit::Int(n)) => {
                self.bump();
                Ok(n)
            }
            _ => Err(self.unexpected("un número entero")),
        }
    }

    /// `a.b[0].c`, `"col con espacios"`, `items[]`.
    fn path(&mut self) -> Result<Path, QueryError> {
        let mut segs = Vec::new();
        match self.bump() {
            Tok::Ident(w, quoted) => {
                if !quoted && KEYWORDS.contains(&w.to_ascii_lowercase().as_str()) {
                    self.i -= 1;
                    return Err(self.err(format!("«{w}» es una palabra reservada; si es una columna, escríbela entre comillas: \"{w}\"")));
                }
                segs.push(Seg::Key(w));
            }
            _ => {
                self.i -= 1;
                return Err(self.unexpected("el nombre de una columna"));
            }
        }
        loop {
            if self.is_op(".") {
                self.bump();
                match self.bump() {
                    Tok::Ident(w, _) => segs.push(Seg::Key(w)),
                    _ => {
                        self.i -= 1;
                        return Err(self.unexpected("un nombre de campo después de «.»"));
                    }
                }
            } else if self.is_op("[") {
                self.bump();
                if self.is_op("]") {
                    segs.push(Seg::Each);
                } else {
                    match self.bump() {
                        Tok::Num(Lit::Int(n)) => segs.push(Seg::Index(n)),
                        Tok::Str(k, _) | Tok::Ident(k, true) => segs.push(Seg::Key(k)),
                        _ => {
                            self.i -= 1;
                            return Err(self.unexpected("un índice entre corchetes"));
                        }
                    }
                }
                self.expect_op("]", "«]»")?;
            } else {
                break;
            }
        }
        let mut p = Path(segs);
        if let Some(t) = &self.table {
            strip_table(&mut p, t);
        }
        Ok(p)
    }

    fn enter(&mut self) -> Result<(), QueryError> {
        if self.depth >= MAX_QUERY_DEPTH {
            return Err(self.err(format!(
                "Consulta demasiado anidada (máx. {MAX_QUERY_DEPTH} niveles)"
            )));
        }
        self.depth += 1;
        Ok(())
    }

    fn or(&mut self) -> Result<Expr, QueryError> {
        let mut v = vec![self.and()?];
        while self.eat_kw("or")
            || (self.is_op("||") && {
                self.bump();
                true
            })
        {
            v.push(self.and()?);
        }
        Ok(if v.len() == 1 {
            v.pop().unwrap()
        } else {
            Expr::Or(v)
        })
    }

    fn and(&mut self) -> Result<Expr, QueryError> {
        let mut v = vec![self.not()?];
        while self.eat_kw("and") {
            v.push(self.not()?);
        }
        Ok(if v.len() == 1 {
            v.pop().unwrap()
        } else {
            Expr::And(v)
        })
    }

    fn not(&mut self) -> Result<Expr, QueryError> {
        if self.eat_kw("not") {
            self.enter()?;
            let e = self.not()?;
            self.depth -= 1;
            return Ok(Expr::Not(Box::new(e)));
        }
        if self.is_op("(") {
            let open = self.at();
            self.enter()?;
            self.bump();
            let e = self.or()?;
            self.depth -= 1;
            if !self.is_op(")") {
                return Err(match self.tok() {
                    Tok::End => err_at(self.s, open, "Falta cerrar este paréntesis"),
                    _ => self.unexpected("«)», AND u OR"),
                });
            }
            self.bump();
            return Ok(e);
        }
        self.predicate()
    }

    fn literal(&mut self) -> Result<Lit, QueryError> {
        let l = match self.tok().clone() {
            Tok::Str(s, _) => Lit::Str(s),
            // "texto" on the value side: a string, as MySQL reads it.
            Tok::Ident(s, true) => Lit::Str(s),
            Tok::Num(n) => n,
            Tok::Ident(w, false) if w.eq_ignore_ascii_case("null") => Lit::Null,
            Tok::Ident(w, false) if w.eq_ignore_ascii_case("true") => Lit::Bool(true),
            Tok::Ident(w, false) if w.eq_ignore_ascii_case("false") => Lit::Bool(false),
            Tok::Ident(w, false)
                if ["date", "timestamp", "time"].contains(&w.to_ascii_lowercase().as_str()) =>
            {
                self.bump();
                match self.tok().clone() {
                    Tok::Str(s, _) => Lit::Str(s),
                    _ => {
                        return Err(self
                            .unexpected("una fecha entre comillas, por ejemplo DATE '2024-01-31'"))
                    }
                }
            }
            Tok::Ident(w, false) => {
                return Err(self.err(format!(
                    "«{w}» no es un valor; si es texto, ponlo entre comillas simples: '{w}'"
                )));
            }
            _ => return Err(self.unexpected("un valor: número, 'texto', TRUE, FALSE o NULL")),
        };
        self.bump();
        Ok(l)
    }

    fn text(&mut self, what: &str) -> Result<String, QueryError> {
        match self.tok().clone() {
            Tok::Str(s, _) | Tok::Ident(s, true) => {
                self.bump();
                Ok(s)
            }
            _ => Err(self.unexpected(what)),
        }
    }

    fn predicate(&mut self) -> Result<Expr, QueryError> {
        // exists(col) / missing(col)
        for (w, op) in [("exists", Op::Exists), ("missing", Op::Missing)] {
            if self.kw(w) && matches!(self.toks.get(self.i + 1).map(|t| &t.1), Some(Tok::Op("("))) {
                self.bump();
                self.bump();
                let p = self.path()?;
                self.expect_op(")", "«)»")?;
                return Ok(Expr::Cond(Cond::new(p, op)));
            }
        }
        // A literal on the left: `30 < edad`.
        if matches!(self.tok(), Tok::Num(_) | Tok::Str(..)) {
            let l = self.literal()?;
            let op = self
                .cmp_op()
                .ok_or_else(|| self.unexpected("un operador de comparación"))?;
            let (func, path) = self.func_path()?;
            let flipped = match op {
                CmpOp::Gt => CmpOp::Lt,
                CmpOp::Ge => CmpOp::Le,
                CmpOp::Lt => CmpOp::Gt,
                CmpOp::Le => CmpOp::Ge,
                o => o,
            };
            return Ok(Expr::Cond(Cond {
                quant: Quant::Any,
                func,
                path,
                op: Op::Cmp(flipped, l),
            }));
        }
        if matches!(self.tok(), Tok::End) {
            return Err(
                self.err("La consulta está incompleta: falta una condición, por ejemplo edad > 30")
            );
        }
        let (func, path) = self.func_path()?;
        let cond = |op: Op| {
            Expr::Cond(Cond {
                quant: Quant::Any,
                func,
                path: path.clone(),
                op,
            })
        };
        if let Some(op) = self.cmp_op() {
            let l = self.literal()?;
            return Ok(cond(Op::Cmp(op, l)));
        }
        if self.eat_kw("is") {
            let neg = self.eat_kw("not");
            if self.eat_kw("null") {
                return Ok(if neg {
                    cond(Op::Cmp(CmpOp::Ne, Lit::Null))
                } else {
                    Expr::Or(vec![cond(Op::Missing), cond(Op::Cmp(CmpOp::Eq, Lit::Null))])
                });
            }
            let t = match self.tok() {
                Tok::Ident(w, _) => crate::query::TypeName::from_word(w),
                _ => None,
            };
            let Some(t) = t else {
                return Err(self.unexpected(
                    "NULL, NOT NULL o un tipo (int, float, number, string, bool, date, datetime…)",
                ));
            };
            self.bump();
            let e = cond(Op::Is(t));
            return Ok(if neg { Expr::Not(Box::new(e)) } else { e });
        }
        let neg = self.eat_kw("not");
        let e = if self.eat_kw("in") {
            self.expect_op("(", "«(» con la lista de valores")?;
            let mut v = Vec::new();
            if !self.is_op(")") {
                loop {
                    v.push(self.literal()?);
                    if self.is_op(",") {
                        self.bump();
                    } else {
                        break;
                    }
                }
            }
            self.expect_op(")", "«,» o «)»")?;
            cond(Op::In(v))
        } else if self.eat_kw("between") {
            let a = self.literal()?;
            if !self.eat_kw("and") {
                return Err(self.unexpected("AND en BETWEEN … AND …"));
            }
            let b = self.literal()?;
            Expr::And(vec![
                cond(Op::Cmp(CmpOp::Ge, a)),
                cond(Op::Cmp(CmpOp::Le, b)),
            ])
        } else if self.kw("like") || self.kw("ilike") {
            let ci = self.kw("ilike");
            self.bump();
            let at = self.at();
            let pat = self.text("un patrón entre comillas, por ejemplo 'Ana%'")?;
            like(&pat, ci)
                .map(cond)
                .map_err(|m| err_at(self.s, at, m))?
        } else if self.kw("regexp") || self.kw("rlike") {
            self.bump();
            let at = self.at();
            let pattern = self.text("una expresión regular entre comillas")?;
            if let Err(e) = regex::Regex::new(&pattern) {
                let msg = e.to_string();
                let short = msg
                    .lines()
                    .last()
                    .unwrap_or(&msg)
                    .trim()
                    .trim_start_matches("error: ")
                    .to_string();
                return Err(err_at(
                    self.s,
                    at,
                    format!("Expresión regular no válida: {short}"),
                ));
            }
            cond(Op::Regex { pattern, ci: false })
        } else if neg {
            return Err(self.unexpected("IN, BETWEEN, LIKE o REGEXP después de NOT"));
        } else {
            return Err(
                self.unexpected("un operador (=, <>, <, >, IN, BETWEEN, LIKE, IS NULL, REGEXP…)")
            );
        };
        Ok(if neg { Expr::Not(Box::new(e)) } else { e })
    }

    fn cmp_op(&mut self) -> Option<CmpOp> {
        let op = match self.tok() {
            Tok::Op("=") | Tok::Op("==") => CmpOp::Eq,
            Tok::Op("!=") | Tok::Op("<>") => CmpOp::Ne,
            Tok::Op("<") => CmpOp::Lt,
            Tok::Op("<=") => CmpOp::Le,
            Tok::Op(">") => CmpOp::Gt,
            Tok::Op(">=") => CmpOp::Ge,
            _ => return None,
        };
        self.bump();
        Some(op)
    }
}

fn strip_table(p: &mut Path, table: &str) {
    if p.0.len() > 1 && matches!(&p.0[0], Seg::Key(k) if k.eq_ignore_ascii_case(table)) {
        p.0.remove(0);
    }
}

fn sql_type(w: &str) -> Option<TypeName> {
    Some(match w.to_ascii_lowercase().as_str() {
        "int" | "integer" | "bigint" | "smallint" | "tinyint" | "signed" | "unsigned" => {
            TypeName::Int
        }
        "float" | "real" | "double" | "decimal" | "numeric" | "number" => TypeName::Float,
        "text" | "varchar" | "char" | "string" | "nvarchar" => TypeName::String,
        "bool" | "boolean" => TypeName::Bool,
        "date" => TypeName::Date,
        "datetime" | "timestamp" => TypeName::DateTime,
        _ => return None,
    })
}

/// A LIKE pattern as the simplest equivalent operator.
fn like(pat: &str, ci: bool) -> Result<Op, String> {
    // Unescape `\%` `\_` `\\` and find the wildcards.
    let mut parts: Vec<(char, bool)> = Vec::new(); // (char, is_wildcard)
    let mut it = pat.chars();
    while let Some(c) = it.next() {
        match c {
            '\\' => match it.next() {
                Some(n) => parts.push((n, false)),
                None => return Err("El patrón LIKE acaba en «\\»".into()),
            },
            '%' | '_' => parts.push((c, true)),
            _ => parts.push((c, false)),
        }
    }
    let lit_of = |v: &[(char, bool)]| -> Option<String> {
        v.iter()
            .all(|x| !x.1)
            .then(|| v.iter().map(|x| x.0).collect())
    };
    let n = parts.len();
    let pct = |i: usize| parts.get(i).is_some_and(|x| x.1 && x.0 == '%');
    if !ci {
        if let Some(t) = lit_of(&parts) {
            return Ok(Op::Cmp(CmpOp::Eq, Lit::Str(t)));
        }
    }
    if n >= 2 && pct(0) && pct(n - 1) {
        if let Some(t) = lit_of(&parts[1..n - 1]).filter(|t| !t.is_empty()) {
            return Ok(Op::Str {
                op: StrOp::Contains,
                text: t,
                ci,
            });
        }
    }
    if n >= 1 && pct(n - 1) {
        if let Some(t) = lit_of(&parts[..n - 1]).filter(|t| !t.is_empty()) {
            return Ok(Op::Str {
                op: StrOp::StartsWith,
                text: t,
                ci,
            });
        }
    }
    if n >= 1 && pct(0) {
        if let Some(t) = lit_of(&parts[1..]).filter(|t| !t.is_empty()) {
            return Ok(Op::Str {
                op: StrOp::EndsWith,
                text: t,
                ci,
            });
        }
    }
    let mut re = String::from("^");
    for (c, w) in parts {
        match (c, w) {
            ('%', true) => re.push_str("(?s:.*)"),
            ('_', true) => re.push_str("(?s:.)"),
            (c, _) => re.push_str(&regex::escape(&c.to_string())),
        }
    }
    re.push('$');
    Ok(Op::Regex { pattern: re, ci })
}

/// Parses a SQL query or a bare WHERE expression.
pub fn parse_sql(s: &str) -> Result<SqlQuery, QueryError> {
    if s.trim().is_empty() {
        return Err(QueryError {
            column: 1,
            message: "La consulta está vacía".into(),
        });
    }
    let toks = lex(s)?;
    let mut p = P {
        s,
        toks,
        i: 0,
        depth: 0,
        table: None,
    };
    let q = p.query()?;
    if let Some(e) = &q.where_ {
        check_depth(e)?;
    }
    Ok(q)
}

/// Whether a query is written in SQL rather than the native language:
/// SELECT / WHERE, or it starts with a column name instead of `.path`.
pub fn looks_like_sql(s: &str) -> bool {
    let t = s.trim_start();
    let first: String = t
        .chars()
        .take_while(|c| c.is_alphabetic())
        .collect::<String>()
        .to_ascii_lowercase();
    if first == "select" || first == "where" {
        return true;
    }
    if t.starts_with('.') || t.starts_with('!') {
        return false;
    }
    if crate::query::parse_query(s).is_ok() {
        return false;
    }
    parse_sql(s).is_ok()
        || t.starts_with(|c: char| c.is_alphabetic() || c == '"' || c == '`')
            && ![
                "exists", "missing", "length", "len", "all", "any", "not", "lower", "upper",
                "trim", "substr", "cast",
            ]
            .contains(&first.as_str())
}

fn sql_ident(k: &str) -> String {
    let bare = !k.is_empty()
        && k.chars()
            .next()
            .is_some_and(|c| c.is_alphabetic() || c == '_')
        && k.chars().all(ident_char)
        && !KEYWORDS.contains(&k.to_ascii_lowercase().as_str())
        && !["true", "false", "exists", "missing"].contains(&k.to_ascii_lowercase().as_str());
    if bare {
        k.to_string()
    } else {
        format!("\"{}\"", k.replace('"', "\"\""))
    }
}

/// A path in SQL syntax (`a.b[0]`, `"col 1"`).
pub fn sql_path(p: &Path) -> String {
    let mut s = String::new();
    for (i, seg) in p.0.iter().enumerate() {
        match seg {
            Seg::Key(k) => {
                if i > 0 {
                    s.push('.');
                }
                s.push_str(&sql_ident(k));
            }
            Seg::Index(n) => s.push_str(&format!("[{n}]")),
            Seg::Each => s.push_str("[]"),
        }
    }
    if s.is_empty() || s.starts_with('[') {
        // The record itself / a top-level index has no SQL spelling.
        return String::new();
    }
    s
}

fn sql_lit(l: &Lit) -> String {
    match l {
        Lit::Null => "NULL".into(),
        Lit::Bool(b) => if *b { "TRUE" } else { "FALSE" }.into(),
        Lit::Str(s) => format!("'{}'", s.replace('\'', "''")),
        other => other.to_string(),
    }
}

fn like_escape(t: &str) -> String {
    t.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
        .replace('\'', "''")
}

/// The LIKE pattern a regex built by [`like`] came from (escaped for a SQL
/// literal); `None` for any other regex.
fn regex_as_like(re: &str) -> Option<String> {
    let mut s = re.strip_prefix('^')?.strip_suffix('$')?;
    let mut out = String::new();
    while !s.is_empty() {
        if let Some(r) = s.strip_prefix("(?s:.*)") {
            out.push('%');
            s = r;
        } else if let Some(r) = s.strip_prefix("(?s:.)") {
            out.push('_');
            s = r;
        } else {
            let mut it = s.chars();
            let c = match it.next()? {
                '\\' => it.next().filter(|&c| regex_syntax_char(c))?,
                c if regex_syntax_char(c) => return None,
                c => c,
            };
            out.push_str(&like_escape(&c.to_string()));
            s = it.as_str();
        }
    }
    Some(out)
}

/// Characters `regex::escape` escapes.
fn regex_syntax_char(c: char) -> bool {
    matches!(
        c,
        '\\' | '.'
            | '+'
            | '*'
            | '?'
            | '('
            | ')'
            | '|'
            | '['
            | ']'
            | '{'
            | '}'
            | '^'
            | '$'
            | '#'
            | '&'
            | '-'
            | '~'
    )
}

/// The expression as a SQL WHERE (for the builder ↔ text sync); `None`
/// when it has no SQL spelling (`all(…)`, `~*`, the record itself…).
pub fn to_sql(e: &Expr) -> Option<String> {
    fn go(e: &Expr, out: &mut String, top: bool) -> Option<()> {
        match e {
            Expr::And(v) | Expr::Or(v) => {
                let sep = if matches!(e, Expr::And(_)) {
                    " AND "
                } else {
                    " OR "
                };
                let paren = !top;
                if paren {
                    out.push('(');
                }
                for (i, x) in v.iter().enumerate() {
                    if i > 0 {
                        out.push_str(sep);
                    }
                    go(x, out, false)?;
                }
                if paren {
                    out.push(')');
                }
            }
            Expr::Not(x) => {
                out.push_str("NOT ");
                match **x {
                    Expr::Cond(_) => {
                        out.push('(');
                        go(x, out, true)?;
                        out.push(')');
                    }
                    _ => go(x, out, false)?,
                }
            }
            Expr::Cond(c) => {
                if c.quant == Quant::All {
                    return None;
                }
                let p = sql_path(&c.path);
                if p.is_empty() {
                    return None;
                }
                let lhs = c.func.wrap(&p);
                let lhs = match c.func {
                    Func::Cast(t) => format!("CAST({p} AS {})", t.word().to_uppercase()),
                    _ => lhs,
                };
                match &c.op {
                    Op::Exists if c.func == Func::Value => out.push_str(&format!("exists({p})")),
                    Op::Missing if c.func == Func::Value => out.push_str(&format!("missing({p})")),
                    Op::Exists | Op::Missing => return None,
                    Op::Cmp(o, l) => {
                        let sym = match o {
                            CmpOp::Eq => "=",
                            CmpOp::Ne => "<>",
                            o => o.symbol(),
                        };
                        out.push_str(&format!("{lhs} {sym} {}", sql_lit(l)));
                    }
                    Op::Str { op, text, ci } => {
                        let t = like_escape(text);
                        let pat = match op {
                            StrOp::Contains => format!("%{t}%"),
                            StrOp::StartsWith => format!("{t}%"),
                            StrOp::EndsWith => format!("%{t}"),
                        };
                        out.push_str(&format!(
                            "{lhs} {} '{pat}'",
                            if *ci { "ILIKE" } else { "LIKE" }
                        ));
                    }
                    Op::Regex { pattern, ci: false } => {
                        out.push_str(&format!("{lhs} REGEXP '{}'", pattern.replace('\'', "''")))
                    }
                    Op::Regex { pattern, ci: true } => {
                        // `ILIKE 'A_a'` compiles to a regex; spell it back.
                        let pat = regex_as_like(pattern)?;
                        out.push_str(&format!("{lhs} ILIKE '{pat}'"));
                    }
                    Op::Is(t) => out.push_str(&format!("{lhs} IS {}", t.word())),
                    Op::In(v) => {
                        out.push_str(&format!("{lhs} IN ("));
                        out.push_str(&v.iter().map(sql_lit).collect::<Vec<_>>().join(", "));
                        out.push(')');
                    }
                }
            }
        }
        Some(())
    }
    let mut s = String::new();
    go(e, &mut s, true)?;
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::parse_query;

    fn w(s: &str) -> Expr {
        parse_sql(s)
            .unwrap_or_else(|e| panic!("{s}: {e}"))
            .where_
            .unwrap()
    }

    #[test]
    fn where_compiles_to_the_native_ast() {
        let pairs = [
            (
                "edad > 30 AND ciudad = 'Madrid'",
                ".edad > 30 and .ciudad == \"Madrid\"",
            ),
            (
                "edad >= 18 and (a = 1 or b <> 'x')",
                ".edad >= 18 and (.a == 1 or .b != \"x\")",
            ),
            ("NOT edad < 3", "not .edad < 3"),
            (
                "estado IN ('baja', 'bloqueado', 3)",
                ".estado in [\"baja\", \"bloqueado\", 3]",
            ),
            ("estado NOT IN ('x')", "not .estado in [\"x\"]"),
            ("nombre LIKE 'Ana%'", ".nombre startswith \"Ana\""),
            ("nombre LIKE '%ana%'", ".nombre contains \"ana\""),
            ("nombre ILIKE '%ez'", ".nombre iendswith \"ez\""),
            ("nombre LIKE 'Ana'", ".nombre == \"Ana\""),
            ("nombre LIKE 'A_a'", ".nombre ~ \"^A(?s:.)a$\""),
            ("nombre LIKE '100\\%'", ".nombre == \"100%\""),
            ("x REGEXP '^a.*b$'", ".x ~ \"^a.*b$\""),
            ("user.address.city = 'Bcn'", ".user.address.city == \"Bcn\""),
            (
                "items[0].price > 10 AND tags[] = 'a'",
                ".items[0].price > 10 and .tags[] == \"a\"",
            ),
            (
                "\"nombre completo\" = 'Ana'",
                ".\"nombre completo\" == \"Ana\"",
            ),
            ("`año` = 2024", ".año == 2024"),
            ("población > 1000", ".población > 1000"),
            ("email IS NOT NULL", ".email != null"),
            ("email IS NULL", "missing(.email) or .email == null"),
            ("edad BETWEEN 18 AND 65", ".edad >= 18 and .edad <= 65"),
            ("lower(nombre) = 'ana'", "lower(.nombre) == \"ana\""),
            ("length(nombre) > 3", "length(.nombre) > 3"),
            ("substr(cp, 1, 2) = '08'", "substr(.cp, 1, 2) == \"08\""),
            ("CAST(precio AS INT) >= 10", "cast(.precio as int) >= 10"),
            ("30 < edad", ".edad > 30"),
            ("fecha >= DATE '2024-01-01'", ".fecha >= \"2024-01-01\""),
            ("ciudad = \"Madrid\"", ".ciudad == \"Madrid\""),
            ("x = -2.5 AND y = 'it''s'", ".x == -2.5 and .y == \"it's\""),
            ("edad IS int", ".edad is int"),
            (
                "exists(email) and missing(tel)",
                "exists(.email) and missing(.tel)",
            ),
        ];
        for (sql, native) in pairs {
            assert_eq!(w(sql), parse_query(native).unwrap(), "{sql}");
        }
        // AND binds tighter than OR.
        assert_eq!(
            w("a = 1 OR b = 2 AND c = 3"),
            parse_query(".a == 1 or (.b == 2 and .c == 3)").unwrap()
        );
        assert_eq!(w("WHERE a = 1"), parse_query(".a == 1").unwrap());
    }

    #[test]
    fn select_from_order_limit() {
        let q = parse_sql("SELECT nombre, edad AS años, lower(ciudad) FROM clientes WHERE edad > 3 ORDER BY edad DESC, nombre LIMIT 10 OFFSET 5;").unwrap();
        assert_eq!(q.table.as_deref(), Some("clientes"));
        assert_eq!(q.limit, Some(10));
        assert_eq!(q.offset, 5);
        let p = q.plan().unwrap();
        let labels: Vec<&str> = p.columns.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(labels, ["nombre", "años", "lower(ciudad)"]);
        assert_eq!(p.order.len(), 2);
        assert!(p.order[0].desc && !p.order[1].desc);
        let q = parse_sql("select * from public.t limit 3, 7").unwrap();
        assert_eq!(
            (q.table.as_deref(), q.offset, q.limit),
            (Some("t"), 3, Some(7))
        );
        assert!(q.where_.is_none());
        // Qualified columns lose the FROM table.
        let q = parse_sql("SELECT t.a FROM t WHERE t.b = 1").unwrap();
        assert_eq!(q.where_.unwrap(), parse_query(".b == 1").unwrap());
        assert!(
            matches!(&q.select[0], SelectItem::Column(c) if c.path == crate::query::parse_path(".a").unwrap())
        );
        // ORDER BY an alias.
        let p = parse_sql("SELECT edad AS e FROM t ORDER BY e")
            .unwrap()
            .plan()
            .unwrap();
        assert_eq!(p.order[0].path, crate::query::parse_path(".edad").unwrap());
    }

    #[test]
    fn aggregates() {
        let q = parse_sql("SELECT ciudad, COUNT(*), AVG(edad) AS media FROM t GROUP BY ciudad ORDER BY 2 DESC LIMIT 3").unwrap();
        let p = q.plan().unwrap();
        let a = p.aggregate.as_ref().unwrap();
        assert_eq!(a.group.len(), 1);
        assert_eq!(a.aggs.len(), 2);
        assert_eq!(a.aggs[1].label, "media");
        assert_eq!(p.order[0].output, Some(1));
        let p = parse_sql("SELECT ciudad, count(*) FROM t GROUP BY ciudad ORDER BY count(*) DESC")
            .unwrap()
            .plan()
            .unwrap();
        assert_eq!(p.order[0].output, Some(1));
        let e = parse_sql("SELECT nombre, COUNT(*) FROM t")
            .unwrap()
            .plan()
            .unwrap_err();
        assert!(e.message.contains("GROUP BY"), "{e}");
        assert!(parse_sql("SELECT SUM(*) FROM t").is_err());
    }

    #[test]
    fn errors_are_spanish_with_position() {
        let e = parse_sql("edad > ").unwrap_err();
        assert!(e.message.contains("valor"), "{e}");
        assert_eq!(e.column, 8);
        let e = parse_sql("nombre = 'Ana").unwrap_err();
        assert_eq!(e.column, 10);
        assert!(e.message.contains("comilla"));
        let e = parse_sql("(a = 1").unwrap_err();
        assert_eq!(e.column, 1);
        assert!(e.message.contains("paréntesis"));
        let e = parse_sql("a = Madrid").unwrap_err();
        assert!(e.message.contains("comillas simples"), "{e}");
        let e = parse_sql("a = 1 b = 2").unwrap_err();
        assert!(e.message.contains("Sobra"), "{e}");
        let e = parse_sql("a ~ 1").unwrap_err();
        assert!(e.message.starts_with("Carácter inesperado"), "{e}");
        let e = parse_sql("a REGEXP '('").unwrap_err();
        assert!(e.message.contains("Expresión regular"), "{e}");
        let e = parse_sql("foo(a) = 1").unwrap_err();
        assert!(e.message.contains("Función desconocida"), "{e}");
        let deep = format!("{}a = 1{}", "(".repeat(100), ")".repeat(100));
        assert!(parse_sql(&deep).unwrap_err().message.contains("anidada"));
    }

    #[test]
    fn printer_round_trips_builder_expressions() {
        for native in [
            ".edad >= 30 and .nombre ~ \"^Ana\" and exists(.email) and .ciudad icontains \"bar\" and .cp == \"08001\"",
            ".a == 1 or .b != \"x\"",
            ".precio < 9.5 and .x is int and .s startswith \"10%_\" and .t endswith \"it's\"",
            "not (.a in [1, \"b\", null]) and missing(.z)",
            "lower(.n) == \"a\" and substr(.cp, 1, 2) == \"08\" and cast(.p as float) > 1",
            ".\"col 1\" == 1 and .user.tags[] == \"x\" and .a[0] > 2",
        ] {
            let e = parse_query(native).unwrap();
            let sql = to_sql(&e).unwrap_or_else(|| panic!("no SQL for {native}"));
            assert_eq!(w(&sql), e, "{native} → {sql}");
        }
        assert!(to_sql(&parse_query("all(.a[] > 1)").unwrap()).is_none());
    }

    #[test]
    fn ilike_with_underscore_keeps_its_sql_spelling() {
        for sql in [
            "nombre ILIKE 'A_a'",
            "nombre ILIKE '%a_b%'",
            "nombre ILIKE 'x\\%_y.z(1)''s'",
        ] {
            let e = w(sql);
            let back = to_sql(&e).unwrap_or_else(|| panic!("no SQL for {sql}"));
            assert_eq!(w(&back), e, "{sql} → {back}");
        }
        // A hand-written case-insensitive regex has no LIKE spelling.
        assert!(to_sql(&parse_query(".a ~* \"^a\\d$\"").unwrap()).is_none());
    }

    #[test]
    fn detection() {
        assert!(looks_like_sql("SELECT * FROM t"));
        assert!(looks_like_sql("edad > 30 AND ciudad = 'Madrid'"));
        assert!(looks_like_sql("where x = 1"));
        assert!(!looks_like_sql(".edad > 30"));
        assert!(!looks_like_sql("exists(.a)"));
        assert!(!looks_like_sql("not .a == 1"));
        assert!(looks_like_sql("nombre LIKE 'A%'"));
    }
}
