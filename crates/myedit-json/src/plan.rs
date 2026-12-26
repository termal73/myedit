//! What a query asks for beyond the filter: projected columns, ordering,
//! LIMIT / OFFSET and grouped aggregates. Filters stream at full speed;
//! ordering keeps a bounded top-N heap when there is a LIMIT, and
//! aggregates fold every match into a bounded table of groups.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use crate::eval::{apply, Filter};
use crate::query::{Func, Path, Seg};
use crate::records::display;
use crate::value::{JVal, Need};

/// ORDER BY without LIMIT keeps at most this many matches in memory.
pub const MAX_SORT: usize = 2_000_000;
/// Distinct groups kept by GROUP BY.
pub const MAX_GROUPS: usize = 100_000;

/// A projected column: `label` ← `func(path)`.
#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub label: String,
    pub path: Path,
    pub func: Func,
}

/// Aggregate functions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AggFunc {
    Count,
    Sum,
    Min,
    Max,
    Avg,
}

impl AggFunc {
    pub fn word(self) -> &'static str {
        match self {
            AggFunc::Count => "count",
            AggFunc::Sum => "sum",
            AggFunc::Min => "min",
            AggFunc::Max => "max",
            AggFunc::Avg => "avg",
        }
    }
}

/// One aggregate column: `func(path)`; `COUNT(*)` has no path.
#[derive(Clone, Debug, PartialEq)]
pub struct Agg {
    pub label: String,
    pub func: AggFunc,
    pub path: Option<Path>,
}

/// GROUP BY columns and aggregates.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Aggregate {
    pub group: Vec<Column>,
    pub aggs: Vec<Agg>,
}

/// An ORDER BY key. In a grouped query `output` names a result column.
#[derive(Clone, Debug, PartialEq)]
pub struct OrderKey {
    pub path: Path,
    pub func: Func,
    pub desc: bool,
    /// Index of the result column it refers to (grouped queries).
    pub output: Option<usize>,
}

/// A complete query plan.
#[derive(Debug, Default)]
pub struct Plan {
    /// WHERE (`None`: every record).
    pub filter: Option<Arc<Filter>>,
    /// SELECT columns (empty: the whole record).
    pub columns: Vec<Column>,
    pub order: Vec<OrderKey>,
    pub limit: Option<u64>,
    pub offset: u64,
    pub aggregate: Option<Aggregate>,
    /// FROM (SQL dumps: the table).
    pub table: Option<String>,
}

impl Plan {
    /// A plan that only filters.
    pub fn filter(f: Arc<Filter>) -> Plan {
        Plan {
            filter: Some(f),
            ..Plan::default()
        }
    }

    /// Delivers matches in file order as they are found.
    pub fn is_streaming(&self) -> bool {
        self.order.is_empty() && self.aggregate.is_none()
    }

    /// Everything the plan reads from a record.
    pub(crate) fn need(&self, filter: Option<&Filter>) -> Need {
        let mut n = filter.map(|f| f.need().clone()).unwrap_or_default();
        for o in &self.order {
            n.add(&o.path);
        }
        if let Some(a) = &self.aggregate {
            for g in &a.group {
                n.add(&g.path);
            }
            for x in &a.aggs {
                if let Some(p) = &x.path {
                    n.add(p);
                }
            }
        }
        n
    }
}

/// A sortable value.
#[derive(Clone, Debug)]
pub enum Key {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
}

impl Key {
    fn rank(&self) -> u8 {
        match self {
            Key::Null => 0,
            Key::Bool(_) => 1,
            Key::Num(_) => 2,
            Key::Str(_) => 3,
        }
    }

    pub fn text(&self) -> String {
        match self {
            Key::Null => "null".into(),
            Key::Bool(b) => b.to_string(),
            Key::Num(x) if x.fract() == 0.0 && x.abs() < 1e15 => format!("{}", *x as i64),
            Key::Num(x) => x.to_string(),
            Key::Str(s) => s.clone(),
        }
    }
}

impl PartialEq for Key {
    fn eq(&self, o: &Key) -> bool {
        self.cmp(o) == Ordering::Equal
    }
}
impl Eq for Key {}
impl PartialOrd for Key {
    fn partial_cmp(&self, o: &Key) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Key {
    fn cmp(&self, o: &Key) -> Ordering {
        match (self, o) {
            (Key::Bool(a), Key::Bool(b)) => a.cmp(b),
            (Key::Num(a), Key::Num(b)) => a.total_cmp(b),
            (Key::Str(a), Key::Str(b)) => a.cmp(b),
            _ => self.rank().cmp(&o.rank()),
        }
    }
}

impl std::hash::Hash for Key {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) {
        match self {
            Key::Null => 0u8.hash(h),
            Key::Bool(b) => b.hash(h),
            Key::Num(x) => x.to_bits().hash(h),
            Key::Str(s) => s.hash(h),
        }
    }
}

fn key_of(v: &JVal<'_>, tabular: bool) -> Key {
    match v {
        JVal::Null => Key::Null,
        JVal::Bool(b) => Key::Bool(*b),
        JVal::Int(i) => Key::Num(*i as f64),
        JVal::UInt(u) => Key::Num(*u as f64),
        JVal::Float(f) => Key::Num(*f),
        // CSV / SQL texts that are numbers sort as numbers.
        JVal::Str(s) if tabular => match crate::query::parse_number(s.trim()) {
            Some(crate::query::Lit::Int(i)) => Key::Num(i as f64),
            Some(crate::query::Lit::UInt(u)) => Key::Num(u as f64),
            Some(crate::query::Lit::Float(f)) => Key::Num(f),
            _ => Key::Str(s.to_string()),
        },
        JVal::Str(s) => Key::Str(s.to_string()),
        other => Key::Str(crate::value::to_json(other)),
    }
}

/// The first value at `path` after `func` (`None`: missing).
pub(crate) fn first_value(root: &JVal<'_>, path: &Path, func: Func) -> Option<JVal<'static>> {
    let mut out = None;
    root.walk(&path.0, &mut |v| {
        out = match func {
            Func::Value => Some(v.to_owned_static()),
            f => apply(f, v),
        };
        false
    });
    out
}

/// Sort/group key at a path.
pub(crate) fn key_at(root: &JVal<'_>, path: &Path, func: Func, tabular: bool) -> Key {
    first_value(root, path, func).map_or(Key::Null, |v| key_of(&v, tabular))
}

/// A key vector compared with per-key direction.
#[derive(Clone, Debug)]
pub(crate) struct SortKey {
    pub keys: Vec<Key>,
    pub desc: Arc<Vec<bool>>,
    /// File order, the tie breaker.
    pub seq: u64,
}

impl PartialEq for SortKey {
    fn eq(&self, o: &SortKey) -> bool {
        self.cmp(o) == Ordering::Equal
    }
}
impl Eq for SortKey {}
impl PartialOrd for SortKey {
    fn partial_cmp(&self, o: &SortKey) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for SortKey {
    fn cmp(&self, o: &SortKey) -> Ordering {
        for (i, (a, b)) in self.keys.iter().zip(&o.keys).enumerate() {
            let c = a.cmp(b);
            let c = if self.desc.get(i).copied().unwrap_or(false) {
                c.reverse()
            } else {
                c
            };
            if c != Ordering::Equal {
                return c;
            }
        }
        self.seq.cmp(&o.seq)
    }
}

/// Accumulator of one aggregate.
#[derive(Clone, Debug)]
pub(crate) enum Acc {
    Count(u64),
    Sum(f64, u64),
    Min(Option<Key>),
    Max(Option<Key>),
    Avg(f64, u64),
}

impl Acc {
    fn new(f: AggFunc) -> Acc {
        match f {
            AggFunc::Count => Acc::Count(0),
            AggFunc::Sum => Acc::Sum(0.0, 0),
            AggFunc::Min => Acc::Min(None),
            AggFunc::Max => Acc::Max(None),
            AggFunc::Avg => Acc::Avg(0.0, 0),
        }
    }

    fn add(&mut self, v: Option<Key>) {
        let num = |k: &Key| match k {
            Key::Num(x) => Some(*x),
            _ => None,
        };
        match (self, v) {
            (Acc::Count(n), Some(k)) if !matches!(k, Key::Null) => *n += 1,
            (Acc::Sum(s, n), Some(k)) | (Acc::Avg(s, n), Some(k)) => {
                if let Some(x) = num(&k) {
                    *s += x;
                    *n += 1;
                }
            }
            (Acc::Min(m), Some(k))
                if !matches!(k, Key::Null) && m.as_ref().is_none_or(|x| k < *x) =>
            {
                *m = Some(k);
            }
            (Acc::Max(m), Some(k))
                if !matches!(k, Key::Null) && m.as_ref().is_none_or(|x| k > *x) =>
            {
                *m = Some(k);
            }
            _ => {}
        }
    }

    fn merge(&mut self, o: &Acc) {
        match (self, o) {
            (Acc::Count(a), Acc::Count(b)) => *a += b,
            (Acc::Sum(a, n), Acc::Sum(b, m)) | (Acc::Avg(a, n), Acc::Avg(b, m)) => {
                *a += b;
                *n += m;
            }
            (Acc::Min(a), Acc::Min(Some(b))) if a.as_ref().is_none_or(|x| b < x) => {
                *a = Some(b.clone());
            }
            (Acc::Max(a), Acc::Max(Some(b))) if a.as_ref().is_none_or(|x| b > x) => {
                *a = Some(b.clone());
            }
            _ => {}
        }
    }

    fn result(&self) -> Key {
        match self {
            Acc::Count(n) => Key::Num(*n as f64),
            Acc::Sum(_, 0) | Acc::Avg(_, 0) => Key::Null,
            Acc::Sum(s, _) => Key::Num(*s),
            Acc::Avg(s, n) => Key::Num(*s / *n as f64),
            Acc::Min(k) | Acc::Max(k) => k.clone().unwrap_or(Key::Null),
        }
    }
}

/// Groups being aggregated.
#[derive(Debug, Default)]
pub(crate) struct Groups {
    pub map: HashMap<Vec<Key>, Vec<Acc>>,
    /// Group keys in first-seen order.
    pub order: Vec<Vec<Key>>,
    pub truncated: bool,
}

impl Groups {
    pub fn add(&mut self, a: &Aggregate, root: &JVal<'_>, tabular: bool) {
        let key: Vec<Key> = a
            .group
            .iter()
            .map(|g| key_at(root, &g.path, g.func, tabular))
            .collect();
        let accs = match self.map.get_mut(&key) {
            Some(x) => x,
            None => {
                if self.map.len() >= MAX_GROUPS {
                    self.truncated = true;
                    return;
                }
                self.order.push(key.clone());
                self.map
                    .entry(key)
                    .or_insert_with(|| a.aggs.iter().map(|x| Acc::new(x.func)).collect())
            }
        };
        for (acc, x) in accs.iter_mut().zip(&a.aggs) {
            let v = match &x.path {
                None => Some(Key::Bool(true)), // COUNT(*)
                Some(p) => first_value(root, p, Func::Value).map(|v| key_of(&v, tabular)),
            };
            acc.add(v);
        }
    }

    pub fn merge(&mut self, o: Groups) {
        self.truncated |= o.truncated;
        let mut om = o.map;
        for k in o.order {
            let Some(acc) = om.remove(&k) else { continue };
            let full = self.map.len() >= MAX_GROUPS;
            match self.map.get_mut(&k) {
                Some(mine) => mine.iter_mut().zip(&acc).for_each(|(a, b)| a.merge(b)),
                None if full => self.truncated = true,
                None => {
                    self.order.push(k.clone());
                    self.map.insert(k, acc);
                }
            }
        }
    }
}

/// Result of a grouped query.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AggTable {
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
    /// More than [`MAX_GROUPS`] groups: some were dropped.
    pub truncated: bool,
}

impl AggTable {
    pub(crate) fn build(plan: &Plan, a: &Aggregate, g: Groups) -> AggTable {
        let mut rows: Vec<Vec<Key>> = g
            .order
            .iter()
            .map(|k| {
                let mut r = k.clone();
                r.extend(g.map[k].iter().map(Acc::result));
                r
            })
            .collect();
        if !plan.order.is_empty() {
            rows.sort_by(|x, y| {
                for o in &plan.order {
                    let Some(i) = o.output else { continue };
                    let c = x[i].cmp(&y[i]);
                    let c = if o.desc { c.reverse() } else { c };
                    if c != Ordering::Equal {
                        return c;
                    }
                }
                Ordering::Equal
            });
        }
        let off = plan.offset as usize;
        let rows: Vec<Vec<String>> = rows
            .into_iter()
            .skip(off)
            .take(plan.limit.map_or(usize::MAX, |l| l as usize))
            .map(|r| r.iter().map(Key::text).collect())
            .collect();
        let mut headers: Vec<String> = a.group.iter().map(|g| g.label.clone()).collect();
        headers.extend(a.aggs.iter().map(|x| x.label.clone()));
        AggTable {
            headers,
            rows,
            truncated: g.truncated,
        }
    }
}

/// Values of the projected columns of a record, as (label, value).
pub(crate) fn project(cols: &[Column], root: &JVal<'_>) -> Vec<(String, Option<JVal<'static>>)> {
    cols.iter()
        .map(|c| (c.label.clone(), first_value(root, &c.path, c.func)))
        .collect()
}

/// Display text of an optional value (missing → empty).
pub(crate) fn cell_text(v: &Option<JVal<'_>>) -> String {
    v.as_ref().map(display).unwrap_or_default()
}

/// A label for a path: its last key (`.a.b` → `b`), or its text.
pub fn path_label(p: &Path) -> String {
    match p.0.last() {
        Some(Seg::Key(k)) => k.clone(),
        _ => p.to_string(),
    }
}
