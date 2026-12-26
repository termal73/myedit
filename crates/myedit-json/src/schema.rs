//! Schema inference: a tree of field paths with type counts and statistics.

use std::collections::HashMap;
use std::fmt;

use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

use crate::query::{Lit, Path, Seg};
use crate::value::{JVal, KeySeed};

/// Distinct values tracked per field (later values are only counted).
pub const VALUE_CAP: usize = 256;
/// Strings longer than this are not tracked as values.
pub const MAX_VALUE_CHARS: usize = 120;
/// Fields tracked per object (objects used as maps can have millions).
pub const MAX_FIELDS: usize = 1000;
/// Nodes per schema.
pub const MAX_NODES: usize = 20_000;
/// Nesting below this depth is not described.
const MAX_DEPTH: u32 = 64;

/// Value types distinguished by the schema. `Date` and `DateTime` are
/// ISO 8601 texts in CSV / SQL columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JType {
    Null,
    Bool,
    Int,
    Float,
    String,
    Object,
    Array,
    Date,
    DateTime,
}

/// Number of [`JType`]s.
const NTYPES: usize = 9;

impl JType {
    pub const ALL: [JType; NTYPES] = [
        JType::Null,
        JType::Bool,
        JType::Int,
        JType::Float,
        JType::String,
        JType::Object,
        JType::Array,
        JType::Date,
        JType::DateTime,
    ];

    /// Short Spanish label for badges.
    pub fn label(self) -> &'static str {
        match self {
            JType::Null => "null",
            JType::Bool => "bool",
            JType::Int => "entero",
            JType::Float => "decimal",
            JType::String => "texto",
            JType::Object => "objeto",
            JType::Array => "array",
            JType::Date => "fecha",
            JType::DateTime => "fecha y hora",
        }
    }

    /// The query type name (`is …`).
    pub fn query_word(self) -> &'static str {
        match self {
            JType::Null => "null",
            JType::Bool => "bool",
            JType::Int => "int",
            JType::Float => "float",
            JType::String => "string",
            JType::Object => "object",
            JType::Array => "array",
            JType::Date => "date",
            JType::DateTime => "datetime",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum NumKey {
    I(i64),
    U(u64),
    F(u64),
}

/// A frequent value of a field.
#[derive(Clone, Debug, PartialEq)]
pub struct TopValue {
    /// As a query literal (`"text"`, `12`, `true`, `null`).
    pub literal: Lit,
    pub count: u64,
}

/// Statistics of the values seen at one path.
#[derive(Clone, Debug, Default)]
pub struct NodeStats {
    /// Occurrences per type, indexed like [`JType::ALL`].
    pub types: [u64; NTYPES],
    pub num_min: Option<f64>,
    pub num_max: Option<f64>,
    pub str_len_min: Option<u64>,
    pub str_len_max: Option<u64>,
    pub arr_len_min: Option<u64>,
    pub arr_len_max: Option<u64>,
    pub arr_len_sum: u64,
    trues: u64,
    strs: HashMap<Box<str>, u64>,
    nums: HashMap<NumKey, u64>,
    /// Some values were not tracked (too many distinct values or too long).
    pub values_truncated: bool,
}

fn min_opt<T: PartialOrd + Copy>(a: Option<T>, b: T) -> Option<T> {
    Some(match a {
        Some(x) if x <= b => x,
        _ => b,
    })
}

fn max_opt<T: PartialOrd + Copy>(a: Option<T>, b: T) -> Option<T> {
    Some(match a {
        Some(x) if x >= b => x,
        _ => b,
    })
}

impl NodeStats {
    /// Times a value was present here.
    pub fn count(&self) -> u64 {
        self.types.iter().sum()
    }

    pub fn of(&self, t: JType) -> u64 {
        self.types[t as usize]
    }

    /// Types seen, most frequent first.
    pub fn types_seen(&self) -> Vec<(JType, u64)> {
        let mut v: Vec<(JType, u64)> = JType::ALL
            .iter()
            .map(|&t| (t, self.of(t)))
            .filter(|&(_, n)| n > 0)
            .collect();
        v.sort_by_key(|a| std::cmp::Reverse(a.1));
        v
    }

    /// Counts a scalar of a CSV / SQL column (texts that are ISO dates
    /// count as dates).
    pub(crate) fn add_scalar(&mut self, v: &JVal<'_>) {
        match v {
            JVal::Null => self.types[JType::Null as usize] += 1,
            JVal::Bool(b) => {
                self.types[JType::Bool as usize] += 1;
                self.trues += *b as u64;
            }
            JVal::Int(i) => {
                self.types[JType::Int as usize] += 1;
                self.num(*i as f64);
                self.track_num(NumKey::I(*i));
            }
            JVal::UInt(u) => {
                self.types[JType::Int as usize] += 1;
                self.num(*u as f64);
                self.track_num(NumKey::U(*u));
            }
            JVal::Float(f) => {
                self.types[JType::Float as usize] += 1;
                self.num(*f);
                self.track_num(NumKey::F(f.to_bits()));
            }
            JVal::Str(s) => {
                let t = if crate::records::is_date(s) {
                    JType::Date
                } else if crate::records::is_datetime(s) {
                    JType::DateTime
                } else {
                    JType::String
                };
                self.types[t as usize] += 1;
                self.track_str(s);
            }
            JVal::Arr(..) => self.types[JType::Array as usize] += 1,
            JVal::Obj(..) => self.types[JType::Object as usize] += 1,
        }
    }

    /// The column type the values seen here fit (CSV / SQL).
    pub fn col_type(&self) -> crate::records::ColType {
        use crate::records::ColType;
        let n = |t: JType| self.types[t as usize];
        let kinds = [
            (JType::Int, ColType::Int),
            (JType::Float, ColType::Decimal),
            (JType::Bool, ColType::Bool),
            (JType::Date, ColType::Date),
            (JType::DateTime, ColType::DateTime),
            (JType::String, ColType::Text),
            (JType::Object, ColType::Text),
            (JType::Array, ColType::Text),
        ];
        let mut t = crate::records::TypeTally::default();
        for (j, c) in kinds {
            if n(j) > 0 {
                t.add(c);
            }
        }
        t.decide()
    }

    fn num(&mut self, x: f64) {
        self.num_min = min_opt(self.num_min, x);
        self.num_max = max_opt(self.num_max, x);
    }

    fn track_num(&mut self, k: NumKey) {
        if let Some(c) = self.nums.get_mut(&k) {
            *c += 1;
        } else if self.nums.len() < VALUE_CAP {
            self.nums.insert(k, 1);
        } else {
            self.values_truncated = true;
        }
    }

    fn track_str(&mut self, s: &str) {
        let chars = s.chars().count() as u64;
        self.str_len_min = min_opt(self.str_len_min, chars);
        self.str_len_max = max_opt(self.str_len_max, chars);
        if chars as usize > MAX_VALUE_CHARS {
            self.values_truncated = true;
        } else if let Some(c) = self.strs.get_mut(s) {
            *c += 1;
        } else if self.strs.len() < VALUE_CAP {
            self.strs.insert(s.into(), 1);
        } else {
            self.values_truncated = true;
        }
    }

    /// The `n` most frequent values (strings, numbers, booleans, null).
    pub fn top_values(&self, n: usize) -> Vec<TopValue> {
        let mut v: Vec<TopValue> = Vec::new();
        v.extend(self.strs.iter().map(|(s, &c)| TopValue {
            literal: Lit::Str(s.to_string()),
            count: c,
        }));
        v.extend(self.nums.iter().map(|(k, &c)| TopValue {
            literal: match *k {
                NumKey::I(i) => Lit::Int(i),
                NumKey::U(u) => Lit::UInt(u),
                NumKey::F(b) => Lit::Float(f64::from_bits(b)),
            },
            count: c,
        }));
        let bools = self.of(JType::Bool);
        if self.trues > 0 {
            v.push(TopValue {
                literal: Lit::Bool(true),
                count: self.trues,
            });
        }
        if bools > self.trues {
            v.push(TopValue {
                literal: Lit::Bool(false),
                count: bools - self.trues,
            });
        }
        if self.of(JType::Null) > 0 {
            v.push(TopValue {
                literal: Lit::Null,
                count: self.of(JType::Null),
            });
        }
        v.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| a.literal.to_string().cmp(&b.literal.to_string()))
        });
        v.truncate(n);
        v
    }

    /// Distinct values tracked (a lower bound when `values_truncated`).
    pub fn distinct(&self) -> usize {
        self.strs.len() + self.nums.len()
    }

    fn merge(&mut self, o: &NodeStats) {
        for i in 0..NTYPES {
            self.types[i] += o.types[i];
        }
        if let Some(x) = o.num_min {
            self.num_min = min_opt(self.num_min, x);
        }
        if let Some(x) = o.num_max {
            self.num_max = max_opt(self.num_max, x);
        }
        if let Some(x) = o.str_len_min {
            self.str_len_min = min_opt(self.str_len_min, x);
        }
        if let Some(x) = o.str_len_max {
            self.str_len_max = max_opt(self.str_len_max, x);
        }
        if let Some(x) = o.arr_len_min {
            self.arr_len_min = min_opt(self.arr_len_min, x);
        }
        if let Some(x) = o.arr_len_max {
            self.arr_len_max = max_opt(self.arr_len_max, x);
        }
        self.arr_len_sum += o.arr_len_sum;
        self.trues += o.trues;
        self.values_truncated |= o.values_truncated;
        for (k, &c) in &o.strs {
            if let Some(x) = self.strs.get_mut(k) {
                *x += c;
            } else if self.strs.len() < VALUE_CAP {
                self.strs.insert(k.clone(), c);
            } else {
                self.values_truncated = true;
            }
        }
        for (k, &c) in &o.nums {
            if let Some(x) = self.nums.get_mut(k) {
                *x += c;
            } else if self.nums.len() < VALUE_CAP {
                self.nums.insert(*k, c);
            } else {
                self.values_truncated = true;
            }
        }
    }
}

/// One path of the schema tree.
#[derive(Clone, Debug, Default)]
pub struct SchemaNode {
    pub stats: NodeStats,
    /// Object fields in first-seen order.
    pub fields: Vec<(String, SchemaNode)>,
    index: HashMap<String, usize>,
    /// Array elements (path segment `[]`).
    pub items: Option<Box<SchemaNode>>,
    /// Keys not described because of [`MAX_FIELDS`] / [`MAX_NODES`].
    pub extra_keys: u64,
}

impl SchemaNode {
    fn child(&mut self, k: &str, budget: &mut usize) -> Option<&mut SchemaNode> {
        let i = match self.index.get(k) {
            Some(&i) => i,
            None => {
                if self.fields.len() >= MAX_FIELDS || *budget == 0 {
                    return None;
                }
                *budget -= 1;
                self.fields.push((k.to_string(), SchemaNode::default()));
                self.index.insert(k.to_string(), self.fields.len() - 1);
                self.fields.len() - 1
            }
        };
        Some(&mut self.fields[i].1)
    }

    fn merge(&mut self, o: &SchemaNode, budget: &mut usize) {
        self.stats.merge(&o.stats);
        self.extra_keys += o.extra_keys;
        for (k, child) in &o.fields {
            match self.child(k, budget) {
                Some(c) => c.merge(child, budget),
                None => self.extra_keys += child.stats.count(),
            }
        }
        if let Some(it) = &o.items {
            if self.items.is_none() {
                if *budget == 0 {
                    return;
                }
                *budget -= 1;
            }
            self.items
                .get_or_insert_with(Box::default)
                .merge(it, budget);
        }
    }

    /// Times objects were seen here (the base for field presence).
    pub fn objects(&self) -> u64 {
        self.stats.of(JType::Object)
    }

    /// Child node by path segment.
    pub fn get(&self, seg: &Seg) -> Option<&SchemaNode> {
        match seg {
            Seg::Key(k) => self.index.get(k.as_str()).map(|&i| &self.fields[i].1),
            Seg::Each | Seg::Index(_) => self.items.as_deref(),
        }
    }

    fn walk_paths<'s>(&'s self, prefix: &mut Vec<Seg>, out: &mut Vec<(Path, &'s SchemaNode)>) {
        for (k, c) in &self.fields {
            prefix.push(Seg::Key(k.clone()));
            out.push((Path(prefix.clone()), c));
            c.walk_paths(prefix, out);
            prefix.pop();
        }
        if let Some(it) = &self.items {
            prefix.push(Seg::Each);
            out.push((Path(prefix.clone()), it));
            it.walk_paths(prefix, out);
            prefix.pop();
        }
    }
}

/// The inferred structure of the records of a file.
#[derive(Clone, Debug, Default)]
pub struct Schema {
    /// The record root (path `.`).
    pub root: SchemaNode,
    /// Records described.
    pub records: u64,
    /// Records that were not valid JSON.
    pub errors: u64,
    /// The first invalid record: offset and parser message.
    pub first_error: Option<(u64, String)>,
    /// Whether the whole file was described (false while running or when
    /// limited to a sample).
    pub complete: bool,
    nodes: usize,
}

impl Schema {
    /// Every path with its node, in tree order (root excluded).
    pub fn paths(&self) -> Vec<(Path, &SchemaNode)> {
        let mut out = Vec::new();
        self.root.walk_paths(&mut Vec::new(), &mut out);
        out
    }

    /// The node at `path`.
    pub fn node(&self, path: &Path) -> Option<&SchemaNode> {
        let mut n = &self.root;
        for s in &path.0 {
            n = n.get(s)?;
        }
        Some(n)
    }

    /// Fraction (0..=1) of the parent objects (or records for top-level
    /// fields) where `path` is present. `None` for array items.
    pub fn presence(&self, path: &Path) -> Option<f64> {
        let (last, parent) = path.0.split_last()?;
        if !matches!(last, Seg::Key(_)) {
            return None;
        }
        let p = self.node(&Path(parent.to_vec()))?;
        let n = self.node(path)?;
        let base = p.objects();
        (base > 0).then(|| n.stats.count() as f64 / base as f64)
    }

    /// Nodes in the tree.
    pub fn node_count(&self) -> usize {
        self.nodes
    }

    pub(crate) fn add_record(&mut self, bytes: &[u8], offset: u64) {
        let mut budget = MAX_NODES.saturating_sub(self.nodes);
        let before = budget;
        let mut de = serde_json::Deserializer::from_slice(bytes);
        let r = Walk {
            node: &mut self.root,
            budget: &mut budget,
            depth: 0,
        }
        .deserialize(&mut de)
        .and_then(|_| de.end());
        self.nodes += before - budget;
        match r {
            Ok(()) => self.records += 1,
            Err(e) => {
                self.errors += 1;
                if self.first_error.is_none() {
                    self.first_error = Some((offset, e.to_string()));
                }
            }
        }
    }

    /// Adds one CSV / SQL row given as (column, value).
    pub(crate) fn add_fields(&mut self, fields: &[(std::borrow::Cow<'_, str>, JVal<'_>)]) {
        let mut budget = MAX_NODES.saturating_sub(self.nodes);
        let before = budget;
        self.root.stats.types[JType::Object as usize] += 1;
        for (k, v) in fields {
            match self.root.child(k, &mut budget) {
                Some(c) => c.stats.add_scalar(v),
                None => self.root.extra_keys += 1,
            }
        }
        self.nodes += before - budget;
        self.records += 1;
    }

    /// Counts a record that could not be read.
    pub(crate) fn add_error(&mut self, offset: u64, msg: String) {
        self.errors += 1;
        if self.first_error.is_none() {
            self.first_error = Some((offset, msg));
        }
    }

    pub(crate) fn merge(&mut self, o: &Schema) {
        let mut budget = MAX_NODES.saturating_sub(self.nodes);
        let before = budget;
        self.root.merge(&o.root, &mut budget);
        self.nodes += before - budget;
        self.records += o.records;
        self.errors += o.errors;
        if self.first_error.is_none() {
            self.first_error.clone_from(&o.first_error);
        }
    }
}

struct Walk<'s> {
    node: &'s mut SchemaNode,
    budget: &'s mut usize,
    depth: u32,
}

impl<'de> DeserializeSeed<'de> for Walk<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Walk<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }
    fn visit_unit<E>(self) -> Result<(), E> {
        self.node.stats.types[JType::Null as usize] += 1;
        Ok(())
    }
    fn visit_bool<E>(self, v: bool) -> Result<(), E> {
        let s = &mut self.node.stats;
        s.types[JType::Bool as usize] += 1;
        s.trues += v as u64;
        Ok(())
    }
    fn visit_i64<E>(self, v: i64) -> Result<(), E> {
        let s = &mut self.node.stats;
        s.types[JType::Int as usize] += 1;
        s.num(v as f64);
        s.track_num(NumKey::I(v));
        Ok(())
    }
    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<(), E> {
        match i64::try_from(v) {
            Ok(i) => self.visit_i64(i),
            Err(_) => {
                let s = &mut self.node.stats;
                s.types[JType::Int as usize] += 1;
                s.num(v as f64);
                s.track_num(NumKey::U(v));
                Ok(())
            }
        }
    }
    fn visit_f64<E>(self, v: f64) -> Result<(), E> {
        let s = &mut self.node.stats;
        s.types[JType::Float as usize] += 1;
        s.num(v);
        s.track_num(NumKey::F(v.to_bits()));
        Ok(())
    }
    fn visit_str<E>(self, v: &str) -> Result<(), E> {
        let s = &mut self.node.stats;
        s.types[JType::String as usize] += 1;
        s.track_str(v);
        Ok(())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        self.node.stats.types[JType::Array as usize] += 1;
        let mut n = 0u64;
        if self.depth >= MAX_DEPTH || (self.node.items.is_none() && *self.budget == 0) {
            while seq.next_element::<IgnoredAny>()?.is_some() {
                n += 1;
            }
        } else {
            if self.node.items.is_none() {
                *self.budget -= 1;
            }
            let items = self.node.items.get_or_insert_with(Box::default);
            while seq
                .next_element_seed(Walk {
                    node: items,
                    budget: self.budget,
                    depth: self.depth + 1,
                })?
                .is_some()
            {
                n += 1;
            }
        }
        let s = &mut self.node.stats;
        s.arr_len_min = min_opt(s.arr_len_min, n);
        s.arr_len_max = max_opt(s.arr_len_max, n);
        s.arr_len_sum += n;
        Ok(())
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        self.node.stats.types[JType::Object as usize] += 1;
        while let Some(k) = map.next_key_seed(KeySeed)? {
            let child = if self.depth >= MAX_DEPTH {
                None
            } else {
                self.node.child(&k, self.budget)
            };
            match child {
                Some(c) => map.next_value_seed(Walk {
                    node: c,
                    budget: self.budget,
                    depth: self.depth + 1,
                })?,
                None => {
                    self.node.extra_keys += 1;
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::parse_path;

    #[test]
    fn stats_and_presence() {
        let mut s = Schema::default();
        for r in [
            r#"{"name":"Ana","age":30,"tags":["a","b"],"addr":{"city":"Bcn"}}"#,
            r#"{"name":"Luis","age":40.5,"tags":[],"addr":{"city":"Bcn","zip":"08001"}}"#,
            r#"{"name":"Ana","age":null,"ok":true}"#,
            r#"{"name":"Eva","ok":false,"ok2":true}"#,
            "nul",
        ] {
            s.add_record(r.as_bytes(), 0);
        }
        assert_eq!(s.records, 4);
        assert_eq!(s.errors, 1);
        assert!(s.first_error.is_some());
        // Nesting past MAX_DEPTH is skipped, never reported as invalid JSON.
        let mut d = Schema::default();
        let deep = format!("{}1{}", "[".repeat(600), "]".repeat(600));
        d.add_record(deep.as_bytes(), 0);
        assert_eq!((d.records, d.errors), (1, 0));
        let p = |x: &str| parse_path(x).unwrap();
        assert_eq!(s.presence(&p(".name")), Some(1.0));
        assert_eq!(s.presence(&p(".age")), Some(0.75));
        assert_eq!(s.presence(&p(".addr.zip")), Some(0.5));
        let age = s.node(&p(".age")).unwrap();
        assert_eq!(
            (
                age.stats.of(JType::Int),
                age.stats.of(JType::Float),
                age.stats.of(JType::Null)
            ),
            (1, 1, 1)
        );
        assert_eq!(
            (age.stats.num_min, age.stats.num_max),
            (Some(30.0), Some(40.5))
        );
        let tags = s.node(&p(".tags")).unwrap();
        assert_eq!(
            (
                tags.stats.arr_len_min,
                tags.stats.arr_len_max,
                tags.stats.arr_len_sum
            ),
            (Some(0), Some(2), 2)
        );
        assert_eq!(s.node(&p(".tags[]")).unwrap().stats.count(), 2);
        let name = s.node(&p(".name")).unwrap();
        let top = name.stats.top_values(2);
        assert_eq!(
            top[0],
            TopValue {
                literal: Lit::Str("Ana".into()),
                count: 2
            }
        );
        assert_eq!(
            (name.stats.str_len_min, name.stats.str_len_max),
            (Some(3), Some(4))
        );
        let ok = s.node(&p(".ok")).unwrap().stats.top_values(5);
        assert_eq!(ok.len(), 2);
        let paths: Vec<String> = s.paths().iter().map(|(p, _)| p.to_string()).collect();
        assert_eq!(
            paths,
            [
                ".name",
                ".age",
                ".tags",
                ".tags[]",
                ".addr",
                ".addr.city",
                ".addr.zip",
                ".ok",
                ".ok2"
            ]
        );

        let mut t = Schema::default();
        t.add_record(br#"{"name":"Ana","new":1}"#, 0);
        s.merge(&t);
        assert_eq!(s.records, 5);
        assert_eq!(s.node(&p(".name")).unwrap().stats.top_values(1)[0].count, 3);
        assert!(s.node(&p(".new")).is_some());
    }

    #[test]
    fn caps_hold() {
        let mut s = Schema::default();
        for i in 0..(VALUE_CAP + 10) {
            s.add_record(
                format!(r#"{{"id":{i},"k{}":1}}"#, i % (MAX_FIELDS + 50)).as_bytes(),
                0,
            );
        }
        assert!(
            s.node(&parse_path(".id").unwrap())
                .unwrap()
                .stats
                .values_truncated
        );
        assert!(s.root.fields.len() <= MAX_FIELDS);
    }
}
