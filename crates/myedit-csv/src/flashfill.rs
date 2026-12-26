//! Flash Fill: learns a small string program from examples (rows where the
//! user typed the wanted value) and applies it to the other rows.
//!
//! A program is a concatenation of parts; each part is a constant or a
//! piece of an input column (the whole value, the k-th word from the start
//! or the end, its first letter, the first or last n characters) with a
//! case change. Words are the runs of letters and digits. Learning
//! enumerates the programs that produce the first example (cheapest first:
//! fewer parts, fewer constant characters) and keeps the first one that
//! reproduces every other example.

use std::collections::BinaryHeap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Case {
    Same,
    Upper,
    Lower,
    Title,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Extract {
    Whole,
    /// Word `k` (0-based from the start, or from the end when negative:
    /// -1 is the last).
    Word(i32),
    /// First letter of word `k`.
    Initial(i32),
    /// First `n` characters.
    Prefix(usize),
    /// Last `n` characters.
    Suffix(usize),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Part {
    Const(String),
    Piece { col: usize, ex: Extract, case: Case },
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Program {
    pub parts: Vec<Part>,
}

fn words(s: &str) -> Vec<&str> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect()
}

fn word_at(s: &str, k: i32) -> Option<&str> {
    let w = words(s);
    let i = if k >= 0 {
        k as usize
    } else {
        w.len().checked_sub((-k) as usize)?
    };
    w.get(i).copied()
}

fn apply_case(s: &str, c: Case) -> String {
    match c {
        Case::Same => s.to_string(),
        Case::Upper => s.to_uppercase(),
        Case::Lower => s.to_lowercase(),
        Case::Title => {
            let mut out = String::with_capacity(s.len());
            let mut start = true;
            for ch in s.chars() {
                if start && ch.is_alphanumeric() {
                    out.extend(ch.to_uppercase());
                    start = false;
                } else {
                    out.extend(ch.to_lowercase());
                }
                if !ch.is_alphanumeric() {
                    start = true;
                }
            }
            out
        }
    }
}

fn extract(s: &str, ex: Extract) -> Option<String> {
    match ex {
        Extract::Whole => Some(s.to_string()),
        Extract::Word(k) => word_at(s, k).map(String::from),
        Extract::Initial(k) => word_at(s, k)
            .and_then(|w| w.chars().next())
            .map(String::from),
        Extract::Prefix(n) => (s.chars().count() >= n).then(|| s.chars().take(n).collect()),
        Extract::Suffix(n) => {
            let len = s.chars().count();
            (len >= n).then(|| s.chars().skip(len - n).collect())
        }
    }
}

impl Part {
    fn eval(&self, inputs: &[String]) -> Option<String> {
        match self {
            Part::Const(c) => Some(c.clone()),
            Part::Piece { col, ex, case } => {
                let v = inputs.get(*col)?;
                extract(v, *ex).map(|s| apply_case(&s, *case))
            }
        }
    }

    fn cost(&self) -> u32 {
        match self {
            Part::Const(c) => 10 + 4 * c.chars().count() as u32,
            Part::Piece { ex, case, .. } => {
                let e = match ex {
                    Extract::Whole => 1,
                    Extract::Word(_) | Extract::Initial(_) => 2,
                    Extract::Prefix(_) | Extract::Suffix(_) => 8,
                };
                10 + e + (*case != Case::Same) as u32
            }
        }
    }
}

impl Program {
    /// The output for a row's values (`None` when a piece does not exist
    /// in it).
    pub fn run(&self, inputs: &[String]) -> Option<String> {
        let mut out = String::new();
        for p in &self.parts {
            out.push_str(&p.eval(inputs)?);
        }
        Some(out)
    }

    /// A short Spanish description.
    pub fn describe(&self, names: &[String]) -> String {
        let name = |c: usize| {
            names
                .get(c)
                .cloned()
                .unwrap_or_else(|| format!("col. {}", c + 1))
        };
        self.parts
            .iter()
            .map(|p| match p {
                Part::Const(c) => format!("«{c}»"),
                Part::Piece { col, ex, case } => {
                    let e = match ex {
                        Extract::Whole => name(*col),
                        Extract::Word(k) if *k >= 0 => {
                            format!("palabra {} de {}", k + 1, name(*col))
                        }
                        Extract::Word(k) => {
                            format!("palabra {} desde el final de {}", -k, name(*col))
                        }
                        Extract::Initial(k) if *k >= 0 => {
                            format!("inicial de la palabra {} de {}", k + 1, name(*col))
                        }
                        Extract::Initial(k) => {
                            format!(
                                "inicial de la palabra {} desde el final de {}",
                                -k,
                                name(*col)
                            )
                        }
                        Extract::Prefix(n) => format!("{n} primeros de {}", name(*col)),
                        Extract::Suffix(n) => format!("{n} últimos de {}", name(*col)),
                    };
                    match case {
                        Case::Same => e,
                        Case::Upper => format!("{e} en mayúsculas"),
                        Case::Lower => format!("{e} en minúsculas"),
                        Case::Title => format!("{e} con inicial mayúscula"),
                    }
                }
            })
            .collect::<Vec<_>>()
            .join(" + ")
    }
}

/// One example: the row's values and the wanted output.
#[derive(Clone, Debug)]
pub struct Example {
    pub inputs: Vec<String>,
    pub output: String,
}

const MAX_CANDIDATES: usize = 20_000;

/// Pieces of `inputs` (not column `target`) that match `out` at byte `i`.
fn pieces_at(inputs: &[String], target: usize, out: &str, i: usize) -> Vec<(usize, Part)> {
    let rest = &out[i..];
    let mut v = Vec::new();
    for (col, val) in inputs.iter().enumerate() {
        if col == target || val.is_empty() {
            continue;
        }
        let nw = words(val).len() as i32;
        let nchars = val.chars().count();
        let mut exs = vec![Extract::Whole];
        for k in 0..nw.min(8) {
            exs.push(Extract::Word(k));
            exs.push(Extract::Word(-(k + 1)));
            exs.push(Extract::Initial(k));
            exs.push(Extract::Initial(-(k + 1)));
        }
        for n in 1..=nchars.min(12) {
            exs.push(Extract::Prefix(n));
            exs.push(Extract::Suffix(n));
        }
        for ex in exs {
            let Some(s) = extract(val, ex) else { continue };
            for case in [Case::Same, Case::Upper, Case::Lower, Case::Title] {
                let t = apply_case(&s, case);
                if !t.is_empty() && rest.starts_with(&t) {
                    // Prefer the plain case when equal.
                    if case != Case::Same && t == s {
                        continue;
                    }
                    v.push((i + t.len(), Part::Piece { col, ex, case }));
                }
            }
        }
    }
    v
}

#[derive(PartialEq, Eq)]
struct State {
    cost: u32,
    pos: usize,
    parts: Vec<Part>,
}

impl Ord for State {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        o.cost.cmp(&self.cost).then(self.pos.cmp(&o.pos))
    }
}
impl PartialOrd for State {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}

/// Learns a program for column `target` from `examples` (at least one).
pub fn learn(examples: &[Example], target: usize) -> Option<Program> {
    let first = examples.first()?;
    let out = first.output.as_str();
    if out.is_empty() {
        return None;
    }
    // Edges from every char boundary.
    let bounds: Vec<usize> = out
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(out.len()))
        .collect();
    let mut edges: Vec<Vec<(usize, Part)>> = vec![Vec::new(); out.len() + 1];
    for &i in &bounds[..bounds.len() - 1] {
        edges[i] = pieces_at(&first.inputs, target, out, i);
        // Constants: up to the next position where a piece starts (or one
        // character at a time).
        for &j in bounds.iter().filter(|&&j| j > i) {
            edges[i].push((j, Part::Const(out[i..j].to_string())));
            if j - i > 32 {
                break;
            }
        }
    }
    let mut heap = BinaryHeap::new();
    heap.push(State {
        cost: 0,
        pos: 0,
        parts: Vec::new(),
    });
    let mut popped = 0;
    while let Some(s) = heap.pop() {
        popped += 1;
        if popped > MAX_CANDIDATES {
            return None;
        }
        if s.pos == out.len() {
            // Adjacent constants are merged (same program, simpler).
            let mut parts: Vec<Part> = Vec::new();
            for p in s.parts {
                match (parts.last_mut(), p) {
                    (Some(Part::Const(a)), Part::Const(b)) => a.push_str(&b),
                    (_, p) => parts.push(p),
                }
            }
            let prog = Program { parts };
            if examples
                .iter()
                .all(|e| prog.run(&e.inputs).as_deref() == Some(e.output.as_str()))
            {
                return Some(prog);
            }
            continue;
        }
        for (j, p) in &edges[s.pos] {
            // Two constants in a row are never better than one.
            if matches!(p, Part::Const(_)) && matches!(s.parts.last(), Some(Part::Const(_))) {
                continue;
            }
            let mut parts = s.parts.clone();
            parts.push(p.clone());
            heap.push(State {
                cost: s.cost + p.cost(),
                pos: *j,
                parts,
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ex(inputs: &[&str], out: &str) -> Example {
        Example {
            inputs: inputs.iter().map(|s| s.to_string()).collect(),
            output: out.into(),
        }
    }

    #[test]
    fn learns_common_patterns() {
        // Initial + surname.
        let p = learn(
            &[
                ex(&["John Smith", ""], "J. Smith"),
                ex(&["Ana María López", ""], "A. López"),
            ],
            1,
        )
        .unwrap();
        assert_eq!(
            p.run(&["Eva Ruiz".into(), String::new()]).unwrap(),
            "E. Ruiz"
        );
        // Combine two columns with a separator and change case.
        let p = learn(
            &[
                ex(&["ana", "garcía", ""], "GARCÍA, Ana"),
                ex(&["luis", "pérez", ""], "PÉREZ, Luis"),
            ],
            2,
        )
        .unwrap();
        assert_eq!(
            p.run(&["eva".into(), "ruiz".into(), String::new()])
                .unwrap(),
            "RUIZ, Eva"
        );
        // Domain of an e-mail.
        let p = learn(
            &[
                ex(&["ana@example.com", ""], "example"),
                ex(&["luis@acme.org", ""], "acme"),
            ],
            1,
        )
        .unwrap();
        assert_eq!(
            p.run(&["x@nbsite.es".into(), String::new()]).unwrap(),
            "nbsite"
        );
        assert!(learn(&[ex(&["a", ""], "")], 1).is_none());
    }
}
