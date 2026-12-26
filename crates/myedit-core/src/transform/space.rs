//! Whitespace operations: trim, blank lines, tabify, indent.

use super::{map_lines, Ctx, Lines};

pub fn trim_end_line(l: &str) -> String {
    l.trim_end().to_string()
}

pub fn trim_start_line(l: &str) -> String {
    l.trim_start().to_string()
}

pub fn trim_both_line(l: &str) -> String {
    l.trim().to_string()
}

pub fn trim_trailing(text: &str) -> String {
    map_lines(text, trim_end_line)
}

pub fn trim_leading(text: &str) -> String {
    map_lines(text, trim_start_line)
}

pub fn trim_both(text: &str) -> String {
    map_lines(text, trim_both_line)
}

/// Removes the lines that are empty or only whitespace.
pub fn remove_empty_lines(text: &str, ctx: &Ctx) -> String {
    let l = Lines::parse(text, ctx.eol);
    let v: Vec<&str> = l
        .bodies
        .iter()
        .copied()
        .filter(|b| !b.trim().is_empty())
        .collect();
    l.render(&v)
}

/// Replaces every run of blank lines by a single one (the first of the run).
pub fn collapse_blank_lines(text: &str, ctx: &Ctx) -> String {
    let l = Lines::parse(text, ctx.eol);
    let mut v: Vec<&str> = Vec::with_capacity(l.bodies.len());
    let mut prev_blank = false;
    for b in &l.bodies {
        let blank = b.trim().is_empty();
        if !(blank && prev_blank) {
            v.push(b);
        }
        prev_blank = blank;
    }
    l.render(&v)
}

/// Converts the leading indentation of every line to tabs (spaces left over
/// stay as spaces).
pub fn tabify_line(line: &str, tab: usize) -> String {
    let tab = tab.max(1);
    let ws_len = line.len() - line.trim_start_matches([' ', '\t']).len();
    if ws_len == 0 {
        return line.to_string();
    }
    let mut col = 0;
    for c in line[..ws_len].chars() {
        col = if c == '\t' {
            (col / tab + 1) * tab
        } else {
            col + 1
        };
    }
    let mut out = "\t".repeat(col / tab);
    out.push_str(&" ".repeat(col % tab));
    out.push_str(&line[ws_len..]);
    out
}

pub fn tabify(text: &str, tab: usize) -> String {
    map_lines(text, |l| tabify_line(l, tab))
}

/// Expands every tab to spaces up to the next tab stop.
pub fn untabify_line(line: &str, tab: usize) -> String {
    let tab = tab.max(1);
    let mut out = String::with_capacity(line.len());
    let mut col = 0;
    for c in line.chars() {
        if c == '\t' {
            let n = tab - col % tab;
            out.extend(std::iter::repeat_n(' ', n));
            col += n;
        } else {
            out.push(c);
            col += 1;
        }
    }
    out
}

pub fn untabify(text: &str, tab: usize) -> String {
    map_lines(text, |l| untabify_line(l, tab))
}

/// Adds one indentation step to every non-blank line.
pub fn indent_line(line: &str, ctx: &Ctx) -> String {
    if line.trim().is_empty() {
        line.to_string()
    } else {
        format!("{}{}", ctx.indent_unit(), line)
    }
}

pub fn indent(text: &str, ctx: &Ctx) -> String {
    map_lines(text, |l| indent_line(l, ctx))
}

/// Removes one indentation step: a tab, or up to `tab_width` spaces.
pub fn outdent_line(line: &str, ctx: &Ctx) -> String {
    if let Some(r) = line.strip_prefix('\t') {
        return r.to_string();
    }
    let n = line
        .chars()
        .take(ctx.tab_width.max(1))
        .take_while(|c| *c == ' ')
        .count();
    line[n..].to_string()
}

pub fn outdent(text: &str, ctx: &Ctx) -> String {
    map_lines(text, |l| outdent_line(l, ctx))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c() -> Ctx {
        Ctx::default()
    }

    #[test]
    fn trims() {
        assert_eq!(trim_trailing("a  \r\n\tb\t \nc "), "a\r\n\tb\nc");
        assert_eq!(trim_leading("  a\r\n\t b  \n"), "a\r\nb  \n");
        assert_eq!(trim_both(" ñ \n"), "ñ\n");
        assert_eq!(trim_both(""), "");
    }

    #[test]
    fn blank_lines() {
        assert_eq!(remove_empty_lines("a\n\n \nb\n", &c()), "a\nb\n");
        assert_eq!(remove_empty_lines("a\r\n\r\nb", &c()), "a\r\nb");
        assert_eq!(remove_empty_lines("\n\n", &c()), "");
        assert_eq!(
            collapse_blank_lines("a\n\n\n\nb\n \n\nc", &c()),
            "a\n\nb\n \nc"
        );
        assert_eq!(
            collapse_blank_lines("a\r\n\r\n\r\nb\r\n", &c()),
            "a\r\n\r\nb\r\n"
        );
    }

    #[test]
    fn tabs() {
        assert_eq!(tabify("        x\n      y\n", 4), "\t\tx\n\t  y\n");
        assert_eq!(tabify("  \tx", 4), "\tx");
        assert_eq!(tabify("a        b", 4), "a        b");
        assert_eq!(untabify("\tx\ta\tb", 4), "    x   a   b");
        assert_eq!(untabify("ñ\tb", 4), "ñ   b");
        assert_eq!(untabify("a\r\n\tb\r\n", 2), "a\r\n  b\r\n");
    }

    #[test]
    fn indentation() {
        assert_eq!(indent("a\n\n b\r\n", &c()), "\ta\n\n\t b\r\n");
        let sp = Ctx {
            indent_with_tabs: false,
            tab_width: 2,
            ..c()
        };
        assert_eq!(indent("a\n", &sp), "  a\n");
        assert_eq!(
            outdent("\ta\n    b\n   c\n d\ne\n", &c()),
            "a\nb\nc\nd\ne\n"
        );
        assert_eq!(outdent("      x", &sp), "    x");
        assert_eq!(outdent("", &c()), "");
    }
}
