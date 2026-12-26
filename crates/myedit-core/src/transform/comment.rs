//! Comment / uncomment lines with a line-comment prefix.

use super::{Ctx, Lines};

/// Line-comment prefix conventionally used by files with this extension
/// (without the dot, any case). Unknown extensions get `//`.
pub fn prefix_for_extension(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "py" | "pyw" | "sh" | "bash" | "zsh" | "fish" | "rb" | "pl" | "pm" | "yml" | "yaml"
        | "toml" | "ps1" | "psm1" | "r" | "mk" | "makefile" | "dockerfile" | "conf"
        | "gitignore" | "cmake" | "nim" | "jl" | "tf" | "cfg" | "properties" | "env" => "#",
        "sql" | "lua" | "hs" | "ada" | "adb" | "ads" | "elm" | "vhd" | "vhdl" => "--",
        "ini" | "reg" | "asm" | "s" | "lisp" | "el" | "clj" | "scm" => ";",
        "bat" | "cmd" => "REM",
        "tex" | "erl" | "m" | "mat" => "%",
        "vim" => "\"",
        _ => "//",
    }
}

fn leading_ws(s: &str) -> &str {
    &s[..s.len() - s.trim_start_matches([' ', '\t']).len()]
}

/// Longest common leading whitespace of the non-blank lines.
fn common_indent<'a>(bodies: &[&'a str]) -> &'a str {
    let mut it = bodies.iter().filter(|b| !b.trim().is_empty());
    let Some(first) = it.next() else { return "" };
    let mut common = leading_ws(first);
    for b in it {
        let ws = leading_ws(b);
        let n = common
            .bytes()
            .zip(ws.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        common = &common[..n];
    }
    common
}

/// Inserts `prefix` + a space after the common indentation of every
/// non-blank line.
pub fn comment_lines(text: &str, ctx: &Ctx) -> String {
    let l = Lines::parse(text, ctx.eol);
    let indent = common_indent(&l.bodies).len();
    let v: Vec<String> = l
        .bodies
        .iter()
        .map(|b| {
            if b.trim().is_empty() {
                (*b).to_string()
            } else {
                format!("{}{} {}", &b[..indent], ctx.comment_prefix, &b[indent..])
            }
        })
        .collect();
    l.render(&v)
}

fn is_commented(body: &str, prefix: &str) -> bool {
    body.trim_start().starts_with(prefix)
}

/// Removes `prefix` (and one following space) from every line that starts
/// with it after its indentation.
pub fn uncomment_lines(text: &str, ctx: &Ctx) -> String {
    let l = Lines::parse(text, ctx.eol);
    let v: Vec<String> = l
        .bodies
        .iter()
        .map(|b| {
            if !is_commented(b, &ctx.comment_prefix) {
                return (*b).to_string();
            }
            let ws = leading_ws(b).len();
            let rest = &b[ws + ctx.comment_prefix.len()..];
            let rest = rest.strip_prefix(' ').unwrap_or(rest);
            format!("{}{}", &b[..ws], rest)
        })
        .collect();
    l.render(&v)
}

/// Uncomments when every non-blank line is commented, comments otherwise.
pub fn toggle_comment(text: &str, ctx: &Ctx) -> String {
    let l = Lines::parse(text, ctx.eol);
    let mut non_blank = l.bodies.iter().filter(|b| !b.trim().is_empty()).peekable();
    let all = non_blank.peek().is_some() && non_blank.all(|b| is_commented(b, &ctx.comment_prefix));
    if all {
        uncomment_lines(text, ctx)
    } else {
        comment_lines(text, ctx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c() -> Ctx {
        Ctx::default()
    }

    #[test]
    fn comment_and_back() {
        let t = "    a\n\n      b\n    c";
        let commented = comment_lines(t, &c());
        assert_eq!(commented, "    // a\n\n    //   b\n    // c");
        assert_eq!(uncomment_lines(&commented, &c()), t);
    }

    #[test]
    fn crlf_and_final_newline_kept() {
        assert_eq!(comment_lines("a\r\nb\r\n", &c()), "// a\r\n// b\r\n");
        assert_eq!(comment_lines("a\nb", &c()), "// a\n// b");
        assert_eq!(comment_lines("", &c()), "");
    }

    #[test]
    fn toggle() {
        assert_eq!(toggle_comment("a\n// b\n", &c()), "// a\n// // b\n");
        assert_eq!(toggle_comment("// a\n\n//b\n", &c()), "a\n\nb\n");
        assert_eq!(toggle_comment("\n\n", &c()), "\n\n");
    }

    #[test]
    fn prefixes() {
        assert_eq!(prefix_for_extension("PY"), "#");
        assert_eq!(prefix_for_extension("rs"), "//");
        assert_eq!(prefix_for_extension("sql"), "--");
        assert_eq!(prefix_for_extension("xyz"), "//");
        let ctx = Ctx::for_extension("sh");
        assert_eq!(comment_lines("ls\n", &ctx), "# ls\n");
        assert_eq!(uncomment_lines("#x\n# y\n", &ctx), "x\ny\n");
    }

    #[test]
    fn multibyte() {
        assert_eq!(comment_lines("ñandú\n", &c()), "// ñandú\n");
    }
}
