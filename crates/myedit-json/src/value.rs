//! A borrowed JSON value parsed only as far as a filter needs.

use std::borrow::Cow;
use std::fmt;

use serde::de::{DeserializeSeed, Deserializer, Visitor};

use crate::query::{Path, Seg};

/// A JSON value borrowing its strings from the record bytes when possible.
/// Objects and arrays only hold the parts a filter looks at.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum JVal<'a> {
    Null,
    Bool(bool),
    Int(i64),
    UInt(u64),
    Float(f64),
    Str(Cow<'a, str>),
    Arr(Vec<JVal<'a>>, usize),
    Obj(Vec<(Cow<'a, str>, JVal<'a>)>, usize),
}

/// Which parts of a record a filter reads: a trie of paths.
#[derive(Clone, Debug, Default)]
pub(crate) struct Need {
    /// The whole value below this point.
    all: bool,
    fields: Vec<(String, Need)>,
    elems: Option<Box<Need>>,
}

static ALL: Need = Need {
    all: true,
    fields: Vec::new(),
    elems: None,
};

impl Need {
    pub fn add(&mut self, path: &Path) {
        let mut n = self;
        for s in &path.0 {
            if n.all {
                return;
            }
            n = match s {
                Seg::Key(k) => {
                    let i = match n.fields.iter().position(|(f, _)| f == k) {
                        Some(i) => i,
                        None => {
                            n.fields.push((k.clone(), Need::default()));
                            n.fields.len() - 1
                        }
                    };
                    &mut n.fields[i].1
                }
                Seg::Index(_) | Seg::Each => n.elems.get_or_insert_with(Box::default),
            };
        }
        *n = Need {
            all: true,
            fields: Vec::new(),
            elems: None,
        };
    }

    /// Whether field `k` of this object is read.
    pub fn wants(&self, k: &str) -> bool {
        self.all || self.fields.iter().any(|(f, _)| f == k)
    }

    /// Everything is read.
    pub fn is_all(&self) -> bool {
        self.all
    }

    /// A need for the whole record.
    pub fn everything() -> Need {
        Need {
            all: true,
            fields: Vec::new(),
            elems: None,
        }
    }

    fn field(&self, k: &str) -> Option<&Need> {
        if self.all {
            return Some(&ALL);
        }
        self.fields.iter().find(|(f, _)| f == k).map(|(_, n)| n)
    }
}

/// Parses `bytes` keeping only what `need` asks for.
/// A record that is not valid JSON (in the parts a filter reads).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidJson {
    /// Byte offset inside the record.
    pub at: usize,
    pub what: &'static str,
}

impl fmt::Display for InvalidJson {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "JSON no válido en el byte {} del registro: {}",
            self.at, self.what
        )
    }
}

impl std::error::Error for InvalidJson {}

/// [`InvalidJson::what`] of a record nested deeper than the parser allows.
const TOO_DEEP: &str = "anidamiento demasiado profundo";

impl InvalidJson {
    /// The record may be valid JSON but nests deeper than supported; report
    /// it apart from invalid records.
    pub fn is_too_deep(&self) -> bool {
        self.what == TOO_DEEP
    }
}

/// Parses `bytes` keeping only what `need` asks for. Values nobody reads
/// are skipped structurally (strings and brackets only), which is several
/// times faster than a validating parse; the parts that are read are
/// validated.
pub(crate) fn parse<'a>(bytes: &'a [u8], need: &Need) -> Result<JVal<'a>, InvalidJson> {
    let mut p = Lazy { b: bytes, i: 0 };
    p.ws();
    let v = p.value(need, 0)?;
    p.ws();
    if p.i != bytes.len() {
        return Err(p.err("contenido después del valor"));
    }
    Ok(v)
}

const MAX_NEST: u32 = 512;

struct Lazy<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Lazy<'a> {
    fn err(&self, what: &'static str) -> InvalidJson {
        InvalidJson { at: self.i, what }
    }

    #[inline]
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    #[inline]
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn value(&mut self, need: &Need, depth: u32) -> Result<JVal<'a>, InvalidJson> {
        if depth > MAX_NEST {
            return Err(self.err(TOO_DEEP));
        }
        match self.peek() {
            Some(b'{') => self.object(need, depth),
            Some(b'[') => self.array(need, depth),
            Some(b'"') => Ok(JVal::Str(self.string()?)),
            Some(b't') => self.word(b"true", JVal::Bool(true)),
            Some(b'f') => self.word(b"false", JVal::Bool(false)),
            Some(b'n') => self.word(b"null", JVal::Null),
            Some(b'-' | b'0'..=b'9') => self.number(),
            None => Err(self.err("falta un valor")),
            Some(_) => Err(self.err("carácter inesperado")),
        }
    }

    fn word(&mut self, w: &[u8], v: JVal<'a>) -> Result<JVal<'a>, InvalidJson> {
        if self.b[self.i..].starts_with(w) {
            self.i += w.len();
            Ok(v)
        } else {
            Err(self.err("literal no válido"))
        }
    }

    fn number(&mut self) -> Result<JVal<'a>, InvalidJson> {
        let s = self.i;
        let mut float = false;
        while let Some(c) = self.peek() {
            match c {
                b'0'..=b'9' | b'-' | b'+' => {}
                b'.' | b'e' | b'E' => float = true,
                _ => break,
            }
            self.i += 1;
        }
        let t =
            std::str::from_utf8(&self.b[s..self.i]).map_err(|_| self.err("número no válido"))?;
        if !float {
            if let Ok(v) = t.parse::<i64>() {
                return Ok(JVal::Int(v));
            }
            if let Ok(v) = t.parse::<u64>() {
                return Ok(JVal::UInt(v));
            }
        }
        match t.parse::<f64>() {
            Ok(v) if t.as_bytes()[t.len() - 1].is_ascii_digit() && !t.starts_with('+') => {
                Ok(JVal::Float(v))
            }
            _ => Err(InvalidJson {
                at: s,
                what: "número no válido",
            }),
        }
    }

    /// At a `"`: the string, borrowed when it has no escapes.
    fn string(&mut self) -> Result<Cow<'a, str>, InvalidJson> {
        let start = self.i + 1;
        let mut j = start;
        let mut esc = false;
        loop {
            if j > self.b.len() {
                return Err(self.err("texto sin cerrar"));
            }
            match memchr::memchr2(b'"', b'\\', &self.b[j..]) {
                None => return Err(self.err("texto sin cerrar")),
                Some(k) if self.b[j + k] == b'\\' => {
                    esc = true;
                    j += k + 2;
                }
                Some(k) => {
                    j += k;
                    break;
                }
            }
        }
        let raw = &self.b[start..j];
        self.i = j + 1;
        if !esc {
            return std::str::from_utf8(raw)
                .map(Cow::Borrowed)
                .map_err(|_| InvalidJson {
                    at: start,
                    what: "UTF-8 no válido",
                });
        }
        // Rare path: let serde_json decode the escapes.
        serde_json::from_slice::<String>(&self.b[start - 1..j + 1])
            .map(Cow::Owned)
            .map_err(|_| InvalidJson {
                at: start,
                what: "escape no válido",
            })
    }

    /// Skips a value without building it.
    fn skip(&mut self) -> Result<(), InvalidJson> {
        match self.peek() {
            Some(b'"') => self.skip_string(),
            Some(b'{' | b'[') => {
                let mut depth = 0usize;
                while let Some(c) = self.peek() {
                    match c {
                        b'"' => {
                            self.skip_string()?;
                            continue;
                        }
                        b'{' | b'[' => depth += 1,
                        b'}' | b']' => {
                            depth -= 1;
                            if depth == 0 {
                                self.i += 1;
                                return Ok(());
                            }
                        }
                        _ => {}
                    }
                    self.i += 1;
                }
                Err(self.err("falta cerrar un objeto o array"))
            }
            Some(_) => {
                let s = self.i;
                while self.peek().is_some_and(|c| {
                    !matches!(c, b',' | b']' | b'}' | b' ' | b'\t' | b'\n' | b'\r')
                }) {
                    self.i += 1;
                }
                if self.i == s {
                    Err(self.err("falta un valor"))
                } else {
                    Ok(())
                }
            }
            None => Err(self.err("falta un valor")),
        }
    }

    fn skip_string(&mut self) -> Result<(), InvalidJson> {
        let mut j = self.i + 1;
        loop {
            if j > self.b.len() {
                return Err(self.err("texto sin cerrar"));
            }
            match memchr::memchr2(b'"', b'\\', &self.b[j..]) {
                None => return Err(self.err("texto sin cerrar")),
                Some(k) if self.b[j + k] == b'\\' => j += k + 2,
                Some(k) => {
                    self.i = j + k + 1;
                    return Ok(());
                }
            }
        }
    }

    fn array(&mut self, need: &Need, depth: u32) -> Result<JVal<'a>, InvalidJson> {
        self.i += 1;
        let elems = if need.all {
            Some(&ALL)
        } else {
            need.elems.as_deref()
        };
        let mut out = Vec::new();
        let mut n = 0;
        self.ws();
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(JVal::Arr(out, 0));
        }
        loop {
            self.ws();
            match elems {
                Some(e) => out.push(self.value(e, depth + 1)?),
                None => self.skip()?,
            }
            n += 1;
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return Ok(JVal::Arr(out, n));
                }
                _ => return Err(self.err("se esperaba «,» o «]»")),
            }
        }
    }

    fn object(&mut self, need: &Need, depth: u32) -> Result<JVal<'a>, InvalidJson> {
        self.i += 1;
        let mut out = Vec::new();
        let mut n = 0;
        self.ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(JVal::Obj(out, 0));
        }
        loop {
            self.ws();
            if self.peek() != Some(b'"') {
                return Err(self.err("se esperaba una clave"));
            }
            let k = self.string()?;
            self.ws();
            if self.peek() != Some(b':') {
                return Err(self.err("se esperaba «:»"));
            }
            self.i += 1;
            self.ws();
            match need.field(&k) {
                Some(child) => {
                    let v = self.value(child, depth + 1)?;
                    out.push((k, v));
                }
                None => self.skip()?,
            }
            n += 1;
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(JVal::Obj(out, n));
                }
                _ => return Err(self.err("se esperaba «,» o «}»")),
            }
        }
    }
}

/// Serialises a value as compact JSON.
pub(crate) fn to_json(v: &JVal<'_>) -> String {
    let mut s = String::new();
    write_json(v, &mut s);
    s
}

pub(crate) fn write_json(v: &JVal<'_>, out: &mut String) {
    match v {
        JVal::Null => out.push_str("null"),
        JVal::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        JVal::Int(i) => out.push_str(&i.to_string()),
        JVal::UInt(u) => out.push_str(&u.to_string()),
        JVal::Float(f) if f.is_finite() => {
            let t = f.to_string();
            out.push_str(&t);
            if !t.contains(['.', 'e', 'E']) {
                out.push_str(".0");
            }
        }
        JVal::Float(_) => out.push_str("null"),
        JVal::Str(s) => out.push_str(&serde_json::to_string(s.as_ref()).unwrap_or_default()),
        JVal::Arr(items, _) => {
            out.push('[');
            for (i, x) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json(x, out);
            }
            out.push(']');
        }
        JVal::Obj(fields, _) => {
            out.push('{');
            for (i, (k, x)) in fields.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k.as_ref()).unwrap_or_default());
                out.push(':');
                write_json(x, out);
            }
            out.push('}');
        }
    }
}

pub(crate) struct KeySeed;

impl<'de> DeserializeSeed<'de> for KeySeed {
    type Value = Cow<'de, str>;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Cow<'de, str>, D::Error> {
        d.deserialize_str(KeySeed)
    }
}

impl<'de> Visitor<'de> for KeySeed {
    type Value = Cow<'de, str>;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a key")
    }
    fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Cow<'de, str>, E> {
        Ok(Cow::Borrowed(v))
    }
    fn visit_str<E>(self, v: &str) -> Result<Cow<'de, str>, E> {
        Ok(Cow::Owned(v.to_owned()))
    }
    fn visit_string<E>(self, v: String) -> Result<Cow<'de, str>, E> {
        Ok(Cow::Owned(v))
    }
}

impl<'a> JVal<'a> {
    /// A copy that owns its strings.
    pub fn to_owned_static(&self) -> JVal<'static> {
        match self {
            JVal::Null => JVal::Null,
            JVal::Bool(b) => JVal::Bool(*b),
            JVal::Int(i) => JVal::Int(*i),
            JVal::UInt(u) => JVal::UInt(*u),
            JVal::Float(f) => JVal::Float(*f),
            JVal::Str(s) => JVal::Str(Cow::Owned(s.to_string())),
            JVal::Arr(v, n) => JVal::Arr(v.iter().map(JVal::to_owned_static).collect(), *n),
            JVal::Obj(f, n) => JVal::Obj(
                f.iter()
                    .map(|(k, v)| (Cow::Owned(k.to_string()), v.to_owned_static()))
                    .collect(),
                *n,
            ),
        }
    }

    /// Calls `f` for every value reached by `segs` (fan-out on `[]`);
    /// stops early when `f` returns false. Returns false if stopped.
    pub fn walk(&self, segs: &[Seg], f: &mut dyn FnMut(&JVal<'a>) -> bool) -> bool {
        let Some((s, rest)) = segs.split_first() else {
            return f(self);
        };
        match (s, self) {
            (Seg::Key(k), JVal::Obj(fields, _)) => {
                for (fk, v) in fields {
                    if fk == k && !v.walk(rest, f) {
                        return false;
                    }
                }
                true
            }
            (Seg::Index(i), JVal::Arr(items, _)) => {
                let idx = if *i < 0 { items.len() as i64 + i } else { *i };
                match usize::try_from(idx).ok().and_then(|i| items.get(i)) {
                    Some(v) => v.walk(rest, f),
                    None => true,
                }
            }
            (Seg::Each, JVal::Arr(items, _)) => items.iter().all(|v| v.walk(rest, f)),
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::parse_path;

    fn need(paths: &[&str]) -> Need {
        let mut n = Need::default();
        for p in paths {
            n.add(&parse_path(p).unwrap());
        }
        n
    }

    #[test]
    fn pruned_parse() {
        let rec = br#"{"a":{"b":1,"c":[1,2,3]},"d":"x\"y","e":[{"f":1,"g":2},{"f":3}]}"#;
        let v = parse(rec, &need(&[".a.b", ".e[].f"])).unwrap();
        let mut got = Vec::new();
        v.walk(&parse_path(".e[].f").unwrap().0, &mut |x| {
            got.push(x.clone());
            true
        });
        assert_eq!(got, vec![JVal::Int(1), JVal::Int(3)]);
        match &v {
            JVal::Obj(f, n) => {
                assert_eq!(*n, 3);
                assert_eq!(f.len(), 2);
            }
            _ => panic!(),
        }
        let v = parse(rec, &need(&[".d"])).unwrap();
        let mut s = None;
        v.walk(&parse_path(".d").unwrap().0, &mut |x| {
            s = Some(x.clone());
            true
        });
        assert_eq!(s, Some(JVal::Str("x\"y".into())));
        assert!(parse(b"{\"a\":1} x", &need(&["."])).is_err());
        let v = parse(br#"[10,20,30]"#, &need(&[".[-1]"])).unwrap();
        let mut last = None;
        v.walk(&parse_path(".[-1]").unwrap().0, &mut |x| {
            last = Some(x.clone());
            true
        });
        assert_eq!(last, Some(JVal::Int(30)));

        // Escaped keys, skipped values with tricky strings, invalid input.
        let v = parse(
            br#"{"skip":{"s":"]}\"","n":[1,{"x":"["}]},"k\"q":-2.5e1}"#,
            &need(&[r#"."k\"q""#]),
        )
        .unwrap();
        let mut got = None;
        v.walk(&parse_path(r#"."k\"q""#).unwrap().0, &mut |x| {
            got = Some(x.clone());
            true
        });
        assert_eq!(got, Some(JVal::Float(-25.0)));
        for bad in [
            &b"{\"a\":tru}"[..],
            b"{\"a\" 1}",
            b"{\"a\":1,}",
            b"[1 2]",
            b"{\"a\":\"x}",
            b"{\"a\":1.}",
            b"",
            b"{\"a\":{\"b\":1}",
        ] {
            assert!(
                parse(bad, &need(&["."])).is_err(),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
        assert_eq!(
            parse(b"18446744073709551615", &need(&["."])).unwrap(),
            JVal::UInt(u64::MAX)
        );
    }
}
