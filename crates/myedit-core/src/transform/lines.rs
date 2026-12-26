//! Line operations: duplicate, delete, move, insert, join, split, reverse.

use super::{Ctx, Lines};

/// Duplicates the lines (each block is repeated once right after itself).
pub fn duplicate_lines(text: &str, ctx: &Ctx) -> String {
    let l = Lines::parse(text, ctx.eol);
    if l.bodies.is_empty() {
        return String::new();
    }
    let mut v = l.bodies.clone();
    v.extend_from_slice(&l.bodies);
    l.render(&v)
}

/// Duplicates the exact text (a selection inside a line).
pub fn duplicate_selection(text: &str) -> String {
    let mut s = String::with_capacity(text.len() * 2);
    s.push_str(text);
    s.push_str(text);
    s
}

/// Inserts an empty line above the block.
pub fn insert_line_above(text: &str, ctx: &Ctx) -> String {
    let l = Lines::parse(text, ctx.eol);
    if l.bodies.is_empty() {
        return l.eol.to_string();
    }
    let mut v = vec![""];
    v.extend_from_slice(&l.bodies);
    // The block always ends up followed by what it was followed by.
    l.render(&v)
}

/// Inserts an empty line below the block.
pub fn insert_line_below(text: &str, ctx: &Ctx) -> String {
    let l = Lines::parse(text, ctx.eol);
    if l.bodies.is_empty() {
        return l.eol.to_string();
    }
    let mut v = l.bodies.clone();
    v.push("");
    // New, empty last line gets no terminator: "abc" becomes "abc" + eol.
    l.render(&v)
}

/// Moves the first line to the end: `[prev][block]` -> `[block][prev]`.
pub fn move_first_to_end(text: &str, ctx: &Ctx) -> String {
    let l = Lines::parse(text, ctx.eol);
    if l.bodies.len() < 2 {
        return text.to_string();
    }
    let mut v = l.bodies[1..].to_vec();
    v.push(l.bodies[0]);
    l.render(&v)
}

/// Moves the last line to the front: `[block][next]` -> `[next][block]`.
pub fn move_last_to_front(text: &str, ctx: &Ctx) -> String {
    let l = Lines::parse(text, ctx.eol);
    if l.bodies.len() < 2 {
        return text.to_string();
    }
    let n = l.bodies.len();
    let mut v = vec![l.bodies[n - 1]];
    v.extend_from_slice(&l.bodies[..n - 1]);
    l.render(&v)
}

/// Joins the lines into one: the next lines lose their leading whitespace,
/// empty ones are dropped, and `ctx.join_sep` goes between the pieces.
pub fn join_lines(text: &str, ctx: &Ctx) -> String {
    let l = Lines::parse(text, ctx.eol);
    let mut out = String::new();
    let mut first = true;
    for b in &l.bodies {
        let piece = if first { *b } else { b.trim_start() };
        if !first && piece.trim().is_empty() {
            continue;
        }
        if !first {
            out.push_str(&ctx.join_sep);
        }
        out.push_str(piece);
        first = false;
    }
    if l.bodies.is_empty() {
        return String::new();
    }
    l.render(&[out])
}

/// Splits every line at each occurrence of `ctx.split_delim` (the delimiter
/// stays at the end of each piece except the last).
pub fn split_lines(text: &str, ctx: &Ctx) -> String {
    if ctx.split_delim.is_empty() {
        return text.to_string();
    }
    let l = Lines::parse(text, ctx.eol);
    let mut out: Vec<String> = Vec::new();
    for b in &l.bodies {
        let mut rest = *b;
        while let Some(i) = rest.find(&ctx.split_delim) {
            let end = i + ctx.split_delim.len();
            out.push(rest[..end].to_string());
            rest = &rest[end..];
        }
        out.push(rest.to_string());
    }
    l.render(&out)
}

/// Hard-wraps every line at `ctx.wrap_width` characters, preferring to break
/// after a space.
pub fn wrap_lines(text: &str, ctx: &Ctx) -> String {
    let width = ctx.wrap_width.max(1);
    let l = Lines::parse(text, ctx.eol);
    let mut out: Vec<String> = Vec::new();
    for b in &l.bodies {
        let chars: Vec<char> = b.chars().collect();
        if chars.len() <= width {
            out.push((*b).to_string());
            continue;
        }
        let mut start = 0;
        while chars.len() - start > width {
            let limit = start + width;
            let cut = chars[start + 1..=limit]
                .iter()
                .rposition(|c| *c == ' ')
                .map(|i| start + 1 + i + 1)
                .unwrap_or(limit);
            out.push(chars[start..cut].iter().collect());
            start = cut;
        }
        out.push(chars[start..].iter().collect());
    }
    l.render(&out)
}

/// Reverses the order of the lines.
pub fn reverse_lines(text: &str, ctx: &Ctx) -> String {
    let l = Lines::parse(text, ctx.eol);
    let v: Vec<&str> = l.bodies.iter().rev().copied().collect();
    l.render(&v)
}

/// Reverses the characters of every line.
pub fn reverse_each_line(text: &str) -> String {
    super::map_lines(text, |l| l.chars().rev().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c() -> Ctx {
        Ctx::default()
    }

    #[test]
    fn duplicate() {
        assert_eq!(duplicate_lines("a\nb\n", &c()), "a\nb\na\nb\n");
        assert_eq!(duplicate_lines("abc", &c()), "abc\nabc");
        assert_eq!(duplicate_lines("a\r\n", &c()), "a\r\na\r\n");
        assert_eq!(duplicate_lines("", &c()), "");
        assert_eq!(duplicate_lines("añ€\n", &c()), "añ€\nañ€\n");
        assert_eq!(duplicate_selection("é€"), "é€é€");
    }

    #[test]
    fn insert_lines() {
        assert_eq!(insert_line_above("abc\n", &c()), "\nabc\n");
        assert_eq!(insert_line_below("abc\n", &c()), "abc\n\n");
        assert_eq!(insert_line_below("abc", &c()), "abc\n");
        assert_eq!(insert_line_above("abc", &c()), "\nabc");
        assert_eq!(insert_line_above("a\r\n", &c()), "\r\na\r\n");
        assert_eq!(insert_line_below("", &Ctx { eol: "\r\n", ..c() }), "\r\n");
    }

    #[test]
    fn moves() {
        assert_eq!(move_first_to_end("p\nb1\nb2\n", &c()), "b1\nb2\np\n");
        assert_eq!(move_last_to_front("b1\nb2\nn\n", &c()), "n\nb1\nb2\n");
        // Last line without terminator: the terminator stays at the very end.
        assert_eq!(move_first_to_end("p\nb", &c()), "b\np");
        assert_eq!(move_last_to_front("b\nn", &c()), "n\nb");
        assert_eq!(move_first_to_end("p\r\nb\r\n", &c()), "b\r\np\r\n");
        assert_eq!(move_first_to_end("only\n", &c()), "only\n");
    }

    #[test]
    fn join() {
        assert_eq!(join_lines("a\n  b\n\n c\n", &c()), "a b c\n");
        assert_eq!(join_lines("a\r\nb", &c()), "a b");
        assert_eq!(join_lines("", &c()), "");
        let ctx = Ctx {
            join_sep: ", ".into(),
            ..c()
        };
        assert_eq!(join_lines("1\n2\n3\n", &ctx), "1, 2, 3\n");
    }

    #[test]
    fn split() {
        assert_eq!(split_lines("a,b,c\nd\n", &c()), "a,\nb,\nc\nd\n");
        assert_eq!(split_lines("a,", &c()), "a,\n");
        let ctx = Ctx {
            split_delim: String::new(),
            ..c()
        };
        assert_eq!(split_lines("a,b", &ctx), "a,b");
    }

    #[test]
    fn wrap() {
        let ctx = Ctx {
            wrap_width: 5,
            ..c()
        };
        assert_eq!(wrap_lines("aa bb cc dd\n", &ctx), "aa bb \ncc dd\n");
        assert_eq!(wrap_lines("abcdefghij", &ctx), "abcde\nfghij");
        assert_eq!(wrap_lines("ñññññññ", &ctx), "ñññññ\nññ");
    }

    #[test]
    fn reverse() {
        assert_eq!(reverse_lines("a\nb\nc\n", &c()), "c\nb\na\n");
        assert_eq!(reverse_lines("a\nb", &c()), "b\na");
        assert_eq!(reverse_lines("a\r\nb\r\n", &c()), "b\r\na\r\n");
        assert_eq!(reverse_each_line("abc\r\nñé"), "cba\r\néñ");
        assert_eq!(reverse_lines("", &c()), "");
    }
}
