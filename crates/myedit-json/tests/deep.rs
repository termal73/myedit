//! Opening hostile JSON must not overflow the stack, which would kill the
//! whole editor. Test threads have 2 MB of stack, like the scan threads.

use std::path::Path;

use myedit_json::{detect, minify, pretty, preview, record_fields, Control, Layout, Mode};

const DEEP: usize = 200_000;

fn hostile() -> Vec<(&'static str, String)> {
    // RUSTSEC-2026-0650: each layer restarts serde_json's nesting limit.
    let mut raw = "1".to_string();
    for _ in 0..400 {
        let text = format!("{}{raw}{}", "[".repeat(120), "]".repeat(120))
            .replace('\\', "\\u005c")
            .replace('"', "\\u0022");
        raw = format!(r#"{{"$serde_json::private::RawValue":"{text}"}}"#);
    }
    vec![
        ("arrays", "[".repeat(DEEP) + &"]".repeat(DEEP)),
        ("objects", r#"{"a":"#.repeat(DEEP) + "1" + &"}".repeat(DEEP)),
        ("unclosed", "[".repeat(DEEP)),
        ("raw value", raw),
    ]
}

#[test]
fn deeply_nested_files_do_not_overflow_the_stack() {
    for (name, doc) in hostile() {
        for text in [doc.clone(), format!("{{\"x\":{doc}}}\n{{\"x\":{doc}}}\n")] {
            let b = text.as_bytes();
            for file in ["a.json", "a.jsonl", "a.txt"] {
                detect(Some(Path::new(file)), b, b.len() as u64);
                detect(
                    Some(Path::new(file)),
                    &b[..b.len().min(4096)],
                    b.len() as u64,
                );
            }
            for mode in [Mode::Document, Mode::Lines] {
                let layout = Layout::build(b, mode, &Control::default()).expect(name);
                record_fields(&layout, b, 0);
            }
            pretty(b, 1 << 16);
            preview(b, 200);
            minify(b, &mut Vec::new());
            // What the panel, the settings and the plugins do.
            let _ = serde_json::from_str::<serde_json::Value>(&text);
        }
    }
}
