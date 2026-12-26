//! Comparison reports: a unified diff (text) and a self-contained HTML
//! page with the changed blocks side by side. Both read only the lines
//! around the changes, so they cost little on huge files with few
//! differences; `max_bytes` caps their size.

use std::fmt::Write;

use crate::{inline_diff, strip_eol, Diff, DiffOptions, Hunk};

/// Line access for reports.
pub trait Lines {
    fn count(&self) -> u64;
    /// Line `n` with its terminator.
    fn line(&self, n: u64) -> Vec<u8>;
}

impl Lines for Vec<&[u8]> {
    fn count(&self) -> u64 {
        self.len() as u64
    }
    fn line(&self, n: u64) -> Vec<u8> {
        self.get(n as usize).map_or_else(Vec::new, |l| l.to_vec())
    }
}

/// Blocks with their surrounding context merged when they are closer than
/// twice the context.
fn groups(hunks: &[Hunk], ctx: u64, la: u64, lb: u64) -> Vec<(u64, u64, u64, u64, Vec<Hunk>)> {
    let mut out: Vec<(u64, u64, u64, u64, Vec<Hunk>)> = Vec::new();
    for h in hunks {
        let s0 = h.left.start.saturating_sub(ctx);
        let back = h.left.start - s0;
        let t0 = h.right.start.saturating_sub(back);
        let s1 = (h.left.end + ctx).min(la);
        let t1 = (h.right.end + (s1 - h.left.end)).min(lb);
        if let Some(g) = out.last_mut() {
            if s0 <= g.1 {
                g.1 = s1;
                g.3 = t1;
                g.4.push(h.clone());
                continue;
            }
        }
        out.push((s0, s1, t0, t1, vec![h.clone()]));
    }
    out
}

/// The phantom empty line after a final terminator is not shown.
fn shown(l: &dyn Lines, n: u64, text: &[u8]) -> bool {
    !(text.is_empty() && n + 1 == l.count())
}

fn push_line(out: &mut String, prefix: char, text: &[u8]) {
    out.push(prefix);
    out.push_str(&String::from_utf8_lossy(strip_eol(text)));
    out.push('\n');
    if strip_eol(text).len() == text.len() {
        out.push_str("\\ No newline at end of file\n");
    }
}

/// Unified diff (`diff -u` format, `ctx` lines of context). Returns the
/// text and whether it was cut at `max_bytes`.
pub fn unified(
    left_name: &str,
    right_name: &str,
    d: &Diff,
    left: &dyn Lines,
    right: &dyn Lines,
    ctx: u64,
    max_bytes: usize,
) -> (String, bool) {
    let mut out = String::new();
    let _ = writeln!(out, "--- {left_name}");
    let _ = writeln!(out, "+++ {right_name}");
    let la = left.count();
    let lb = right.count();
    for (s0, s1, t0, t1, hs) in groups(d.hunks(), ctx, la, lb) {
        if out.len() > max_bytes {
            out.push_str("\n[informe truncado]\n");
            return (out, true);
        }
        let mut body = String::new();
        let (mut na, mut nb) = (0u64, 0u64);
        let (mut pa, mut pb) = (s0, t0);
        let ctx_lines = |body: &mut String, a0: u64, a1: u64, na: &mut u64, nb: &mut u64| {
            for n in a0..a1 {
                let t = left.line(n);
                if shown(left, n, &t) {
                    push_line(body, ' ', &t);
                    *na += 1;
                    *nb += 1;
                }
            }
        };
        for h in &hs {
            ctx_lines(&mut body, pa, h.left.start, &mut na, &mut nb);
            for n in h.left.clone() {
                let t = left.line(n);
                if shown(left, n, &t) {
                    push_line(&mut body, '-', &t);
                    na += 1;
                }
            }
            for n in h.right.clone() {
                let t = right.line(n);
                if shown(right, n, &t) {
                    push_line(&mut body, '+', &t);
                    nb += 1;
                }
            }
            pa = h.left.end;
            pb = h.right.end;
        }
        let _ = pb;
        ctx_lines(&mut body, pa, s1, &mut na, &mut nb);
        let _ = t1;
        let start = |s: u64, n: u64| if n == 0 { s } else { s + 1 };
        let _ = writeln!(
            out,
            "@@ -{},{} +{},{} @@",
            start(s0, na),
            na,
            start(t0, nb),
            nb
        );
        out.push_str(&body);
    }
    (out, false)
}

fn esc(s: &str, out: &mut String) {
    for c in s.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\t' => out.push_str("    "),
            _ => out.push(c),
        }
    }
}

fn marked(text: &str, ranges: &[std::ops::Range<usize>], out: &mut String) {
    let mut p = 0;
    for r in ranges {
        let (s, e) = (r.start.min(text.len()), r.end.min(text.len()));
        if s < p || !text.is_char_boundary(s) || !text.is_char_boundary(e) {
            continue;
        }
        esc(&text[p..s], out);
        out.push_str("<mark>");
        esc(&text[s..e], out);
        out.push_str("</mark>");
        p = e;
    }
    esc(&text[p..], out);
}

/// A self-contained HTML report (side-by-side blocks with `ctx` lines of
/// context, changed characters marked).
#[allow(clippy::too_many_arguments)]
pub fn html(
    left_name: &str,
    right_name: &str,
    d: &Diff,
    opts: &DiffOptions,
    left: &dyn Lines,
    right: &dyn Lines,
    ctx: u64,
    max_bytes: usize,
) -> (String, bool) {
    let mut out = String::new();
    let mut title = String::new();
    esc(&format!("{left_name} ↔ {right_name}"), &mut title);
    let _ = write!(
        out,
        "<!doctype html><html lang=\"es\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
<title>Comparación: {title}</title><style>\
:root{{--bg:#fff;--fg:#1d1d1f;--mut:#6b6b70;--del:#fde4e4;--add:#e2f5e4;--chg:#fff3cf;--mark:#f6b26b;--fill:#f1f1f3;--line:#d9d9de}}\
@media (prefers-color-scheme:dark){{:root{{--bg:#1b1b1f;--fg:#e8e8ea;--mut:#9a9aa2;--del:#4a2426;--add:#1f3d27;--chg:#463c1c;--mark:#8a5a22;--fill:#26262b;--line:#3a3a40}}}}\
body{{background:var(--bg);color:var(--fg);font:14px/1.45 system-ui,sans-serif;margin:16px}}\
h1{{font-size:18px;margin:0 0 4px}}p{{color:var(--mut);margin:0 0 12px}}\
table{{border-collapse:collapse;width:100%;table-layout:fixed;font:12.5px/1.4 ui-monospace,Consolas,monospace}}\
td{{padding:0 6px;white-space:pre-wrap;word-break:break-all;vertical-align:top;border-left:1px solid var(--line)}}\
td.n{{width:4.5em;text-align:right;color:var(--mut);border-left:0}}\
tr.sep td{{background:var(--fill);color:var(--mut);text-align:center}}\
td.del{{background:var(--del)}}td.add{{background:var(--add)}}td.chg{{background:var(--chg)}}td.fill{{background:var(--fill)}}\
mark{{background:var(--mark);color:inherit}}\
</style></head><body><h1>{title}</h1>"
    );
    let la = left.count();
    let lb = right.count();
    let _ = write!(
        out,
        "<p>{} bloques cambiados · izquierda: {} líneas cambiadas de {} · derecha: {} de {}</p><table>",
        d.hunks().len(),
        d.changed_lines(crate::Side::Left),
        la,
        d.changed_lines(crate::Side::Right),
        lb
    );
    if d.hunks().is_empty() {
        out.push_str("<tr><td>Los documentos son iguales.</td></tr>");
    }
    let row = |out: &mut String,
               a: Option<(u64, &str, &str, &[std::ops::Range<usize>])>,
               b: Option<(u64, &str, &str, &[std::ops::Range<usize>])>| {
        out.push_str("<tr>");
        for side in [a, b] {
            match side {
                Some((n, cls, text, ranges)) => {
                    let _ = write!(out, "<td class=\"n\">{}</td><td class=\"{cls}\">", n + 1);
                    marked(text, ranges, out);
                    out.push_str("</td>");
                }
                None => out.push_str("<td class=\"n\"></td><td class=\"fill\"></td>"),
            }
        }
        out.push_str("</tr>\n");
    };
    let text_of = |l: &dyn Lines, n: u64| -> String {
        String::from_utf8_lossy(strip_eol(&l.line(n))).into_owned()
    };
    for (s0, s1, t0, _t1, hs) in groups(d.hunks(), ctx, la, lb) {
        if out.len() > max_bytes {
            out.push_str("</table><p>[informe truncado]</p></body></html>");
            return (out, true);
        }
        let _ = writeln!(
            out,
            "<tr class=\"sep\"><td colspan=\"4\">línea {} ↔ línea {}</td></tr>",
            s0 + 1,
            t0 + 1
        );
        let (mut pa, mut pb) = (s0, t0);
        let equal = |out: &mut String, a0: u64, a1: u64, pb: &mut u64| {
            for n in a0..a1 {
                let ta = text_of(left, n);
                let tb = text_of(right, *pb);
                row(out, Some((n, "", &ta, &[])), Some((*pb, "", &tb, &[])));
                *pb += 1;
            }
        };
        for h in &hs {
            equal(&mut out, pa, h.left.start, &mut pb);
            let nl = h.left.end - h.left.start;
            let nr = h.right.end - h.right.start;
            for k in 0..nl.max(nr) {
                let a = (k < nl).then(|| text_of(left, h.left.start + k));
                let b = (k < nr).then(|| text_of(right, h.right.start + k));
                let (ra, rb) = match (&a, &b) {
                    (Some(x), Some(y)) => inline_diff(x, y, opts),
                    _ => (Vec::new(), Vec::new()),
                };
                let (ca, cb) = if a.is_some() && b.is_some() {
                    ("chg", "chg")
                } else {
                    ("del", "add")
                };
                row(
                    &mut out,
                    a.as_deref()
                        .map(|t| (h.left.start + k, ca, t, ra.as_slice())),
                    b.as_deref()
                        .map(|t| (h.right.start + k, cb, t, rb.as_slice())),
                );
            }
            pa = h.left.end;
            pb = h.right.end;
        }
        equal(&mut out, pa, s1, &mut pb);
    }
    out.push_str("</table></body></html>\n");
    (out, false)
}
