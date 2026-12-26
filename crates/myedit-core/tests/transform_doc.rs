//! Whole-document streaming transforms on a file spanning several read
//! windows, applied as one undo step.

use std::fs;

use myedit_core::transform::apply::apply_with_limit;
use myedit_core::transform::sort::Rng;
use myedit_core::transform::{transform_commands, Ctx};
use myedit_core::Document;

fn cmd(id: &str) -> myedit_core::transform::TransformCommand {
    transform_commands()
        .into_iter()
        .find(|c| c.id == id)
        .unwrap()
}

fn make_file(name: &str, crlf: bool) -> (std::path::PathBuf, String) {
    let eol = if crlf { "\r\n" } else { "\n" };
    let mut rng = Rng(42);
    let mut text = String::new();
    // ~9 MB: more than one 8 MiB window.
    while text.len() < 9 << 20 {
        let n = rng.next_u64();
        text.push_str(&format!(
            "  línea {:06} ñandú  {}{}",
            n % 500_000,
            n % 7,
            eol
        ));
        if n.is_multiple_of(11) {
            text.push_str(eol);
        }
    }
    text.push_str("última sin salto  ");
    let path = std::env::temp_dir().join(format!("myedit-{name}-{}.txt", std::process::id()));
    fs::write(&path, &text).unwrap();
    (path, text)
}

#[test]
fn streamed_trim_and_blank_removal_match_string_version() {
    for crlf in [false, true] {
        let (path, text) = make_file("trim", crlf);
        let ctx = Ctx::default();
        for id in [
            "edit.trim_trailing",
            "edit.trim_leading",
            "edit.remove_empty_lines",
            "sort.dedupe_adjacent",
        ] {
            let c = cmd(id);
            let mut d = Document::open(&path).unwrap();
            while !d.line_count().complete {
                d.poll();
                std::thread::yield_now();
            }
            let o = apply_with_limit(&mut d, 0..0, &c, &ctx, 1 << 20).unwrap();
            let got = d.text(0..d.byte_len()).into_owned();
            let want = (c.run)(&text, &ctx).unwrap();
            assert!(got == want, "{id} crlf={crlf}: streamed result differs");
            if got == text {
                // Nothing to change (no adjacent duplicates in the sample).
                assert!(!o.changed && !d.can_undo(), "{id}");
                continue;
            }
            assert!(o.changed, "{id}");
            assert!(d.undo().is_some());
            assert!(
                d.text(0..d.byte_len()) == text.as_str(),
                "{id}: undo restores"
            );
            assert!(!d.can_undo(), "{id}: single undo step");
        }
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn streamed_external_sort_matches_in_memory_sort() {
    let (path, text) = make_file("sort", false);
    let ctx = Ctx::default();
    let c = cmd("sort.natural");
    let mut d = Document::open(&path).unwrap();
    while !d.line_count().complete {
        d.poll();
        std::thread::yield_now();
    }
    apply_with_limit(&mut d, 0..0, &c, &ctx, 1 << 20).unwrap();
    let got = d.text(0..d.byte_len()).into_owned();
    let want = (c.run)(&text, &ctx).unwrap();
    assert!(got == want, "sorted output differs");
    assert!(d.undo().is_some());
    assert!(d.text(0..d.byte_len()) == text.as_str());
    fs::remove_file(path).unwrap();
}
