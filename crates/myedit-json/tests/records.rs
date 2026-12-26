//! Scanner, filter and job tests on multi-chunk inputs.

use std::sync::Arc;
use std::time::{Duration, Instant};

use myedit_json::{
    collect_matches, AnalysisJob, Control, ExportFormat, ExportJob, Filter, FilterJob, Layout,
    Mode, RecordKind, Source, Stage, CHUNK,
};
use serde_json::Value;

fn record(i: usize) -> String {
    let name = ["Ana", "Luis", "Eva", "José", "Zoë"][i % 5];
    let tricky = match i % 7 {
        0 => r#"comillas \"dentro\" y barra \\"#.to_string(),
        1 => r#"llaves { [ , ] } y : dos puntos"#.to_string(),
        2 => "\\\\\\\\\\\\".to_string(), // six backslashes = three escaped
        3 => r#"\u00e9\n\t"#.to_string(),
        4 => "x".repeat(i % 300),
        5 => r#"\"\"\"\\\""#.to_string(),
        _ => String::new(),
    };
    format!(
        r#"{{"id":{i},"name":"{name}","age":{},"score":{}.5,"tags":["t{}","t{}"],"addr":{{"city":"{}","zip":"0{}"}},"note":"{tricky}","nested":[[{{"a":[]}}],{{}}],"active":{}}}"#,
        18 + i % 60,
        i % 10,
        i % 3,
        i % 4,
        ["Barcelona", "Madrid", "Zaragoza"][i % 3],
        8000 + i % 50,
        i.is_multiple_of(2)
    )
}

/// Records with a long backslash run placed so that it straddles the first
/// chunk boundary at different parities (`shift`).
fn tricky_records(n: usize, shift: usize) -> Vec<String> {
    let mut v: Vec<String> = (0..n).map(record).collect();
    let mut pos = 1usize; // after '['
    let mut i = 0;
    while pos + v[i].len() + 1 < CHUNK as usize - 4096 {
        pos += v[i].len() + 1;
        i += 1;
    }
    // Record i starts at `pos`: its string runs over the boundary.
    let before = CHUNK as usize - pos - 40 + shift;
    let s = format!(
        "{}{}\\\"q{}",
        "a".repeat(before),
        "\\\\".repeat(5),
        "\\\\".repeat(3)
    );
    v[i] = format!(r#"{{"id":{i},"name":"Edge","note":"{s}","age":1}}"#);
    let run = pos + v[i].find("\\\\").unwrap();
    assert!(
        (run..run + 13).contains(&(CHUNK as usize)),
        "the escape run must straddle the chunk boundary"
    );
    v
}

fn array_doc(recs: &[String], pretty: bool) -> Vec<u8> {
    if pretty {
        let mut s = String::from("[\n");
        for (i, r) in recs.iter().enumerate() {
            if i > 0 {
                s.push_str(",\n");
            }
            let v: Value = serde_json::from_str(r).unwrap();
            for l in serde_json::to_string_pretty(&v).unwrap().lines() {
                s.push_str("  ");
                s.push_str(l);
                s.push('\n');
            }
        }
        s.push_str("]\n");
        s.into_bytes()
    } else {
        format!("[{}]", recs.join(",")).into_bytes()
    }
}

/// All records (start offset, bytes, line) through the public filter API.
fn all_records(data: &Vec<u8>, layout: &Layout) -> Vec<(u64, Value, u64)> {
    let f = Filter::parse("exists(.)").unwrap();
    let (mut at, mut line) = (0usize, 0u64);
    collect_matches(data, layout, &f)
        .into_iter()
        .map(|m| {
            let bytes = data.read(m.range.clone());
            line += data[at..m.range.start as usize]
                .iter()
                .filter(|&&c| c == b'\n')
                .count() as u64;
            at = m.range.start as usize;
            assert_eq!(m.line, line, "line of record at {}", m.range.start);
            (
                m.range.start,
                serde_json::from_slice(&bytes).unwrap_or(Value::Null),
                m.index.unwrap(),
            )
        })
        .collect()
}

fn check_array(recs: &[String], pretty: bool) {
    let data = array_doc(recs, pretty);
    assert!(data.len() as u64 > 2 * CHUNK);
    let layout = Layout::build(&data, Mode::Document, &Control::default()).unwrap();
    assert!(matches!(&layout.kind, RecordKind::Array(c) if c.depth == 1 && c.path.is_empty()));
    let got = all_records(&data, &layout);
    let want: Vec<Value> = match serde_json::from_slice::<Value>(&data).unwrap() {
        Value::Array(v) => v,
        _ => unreachable!(),
    };
    assert_eq!(got.len(), want.len());
    for (k, ((_, v, idx), w)) in got.iter().zip(&want).enumerate() {
        assert_eq!(v, w, "record {k}");
        assert_eq!(*idx, k as u64);
    }
}

#[test]
fn array_records_across_chunks() {
    for shift in 0..6 {
        check_array(&tricky_records(60_000, shift), false);
    }
    check_array(&tricky_records(60_000, 0), true);
}

#[test]
fn object_with_big_array() {
    let recs: Vec<String> = (0..40_000).map(record).collect();
    let doc = format!(
        r#"{{"meta":{{"count":3,"arr":[1,2,3],"s":"],["}},"data":{{"items":[{}]}},"after":[[1,2],[3,[4]]],"tail":{{"x":[5]}}}}"#,
        recs.join(",\n")
    );
    let data = doc.into_bytes();
    let layout = Layout::build(&data, Mode::Document, &Control::default()).unwrap();
    match &layout.kind {
        RecordKind::Array(c) => {
            assert_eq!(c.path, vec!["data".to_string(), "items".to_string()]);
            assert_eq!(c.display(), ".data.items[]");
        }
        k => panic!("{k:?}"),
    }
    let got = all_records(&data, &layout);
    assert_eq!(got.len(), recs.len());
    for (k, (_, v, _)) in got.iter().enumerate() {
        assert_eq!(v, &serde_json::from_str::<Value>(&recs[k]).unwrap());
    }
}

#[test]
fn small_documents() {
    let cases: &[(&str, usize)] = &[
        ("[]", 0),
        ("[ ]", 0),
        ("[1, \"a\", null, [2], {}]", 5),
        ("{\"a\": 1}", 1),
        ("{\"x\":[{\"a\":1},{\"a\":2}]}", 2),
        ("42", 1),
    ];
    for &(doc, n) in cases {
        let data = doc.as_bytes().to_vec();
        let layout = Layout::build(&data, Mode::Document, &Control::default()).unwrap();
        let f = Filter::parse("exists(.)").unwrap();
        assert_eq!(collect_matches(&data, &layout, &f).len(), n, "{doc}");
    }
}

fn ndjson(n: usize, crlf: bool) -> Vec<u8> {
    let nl = if crlf { "\r\n" } else { "\n" };
    let mut s = String::from("\u{feff}");
    for i in 0..n {
        s.push_str(&record(i));
        s.push_str(nl);
        if i % 1000 == 7 {
            s.push_str(nl); // blank line
            s.push_str("   ");
            s.push_str(nl);
        }
        if i == n / 2 {
            // A line longer than a chunk.
            s.push_str(&format!(
                r#"{{"id":-1,"name":"Huge","note":"{}"}}"#,
                "z".repeat(CHUNK as usize + 1000)
            ));
            s.push_str(nl);
        }
    }
    s.push_str(&record(n)); // no final newline
    s.into_bytes()
}

#[test]
fn json_lines_records_and_lines() {
    for crlf in [false, true] {
        let data = ndjson(60_000, crlf);
        let layout = Layout::build(&data, Mode::Lines, &Control::default()).unwrap();
        let got = all_records(&data, &layout);
        assert_eq!(got.len(), 60_002);
        assert_eq!(got[0].1["id"], 0);
        assert_eq!(got.last().unwrap().1["id"], 60_000);
        assert!(got.iter().any(|r| r.1["name"] == "Huge"));
        let ids: Vec<i64> = got
            .iter()
            .map(|r| r.1["id"].as_i64().unwrap())
            .filter(|&i| i >= 0)
            .collect();
        assert!(ids.windows(2).all(|w| w[1] == w[0] + 1));
    }
}

/// Reference: evaluate `q` record by record.
fn brute(data: &Vec<u8>, layout: &Layout, q: &str) -> Vec<u64> {
    let all = Filter::parse("exists(.)").unwrap();
    let f = Filter::parse(q).unwrap();
    collect_matches(data, layout, &all)
        .into_iter()
        .filter(|m| f.matches(&data.read(m.range.clone())).unwrap())
        .map(|m| m.range.start)
        .collect()
}

#[test]
fn literal_fast_path_matches_reference() {
    let data = ndjson(60_000, false);
    let layout = Layout::build(&data, Mode::Lines, &Control::default()).unwrap();
    for q in [
        ".name == \"Ana\" and .age > 50",
        ".addr.city == \"Zaragoza\" and .tags[] == \"t2\"",
        ".name == \"Huge\"",
        ".note contains \"dos puntos\"",
        ".name in [\"Eva\", \"Luis\"] and .score >= 9",
        "not (.age < 70)",
        ".name == \"Nadie\"",
    ] {
        let got: Vec<u64> = collect_matches(&data, &layout, &Filter::parse(q).unwrap())
            .iter()
            .map(|m| m.range.start)
            .collect();
        assert_eq!(got, brute(&data, &layout, q), "{q}");
    }
}

fn wait<F: FnMut() -> bool>(mut f: F) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(120), "timeout");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn filter_job_streams_in_file_order() {
    let recs: Vec<String> = (0..60_000).map(record).collect();
    let data = Arc::new(array_doc(&recs, true));
    let layout = Arc::new(Layout::build(&*data, Mode::Document, &Control::default()).unwrap());
    let q = ".age >= 40 and .addr.city ~ \"^(Bar|Zar)\"";
    let filter = Arc::new(Filter::parse(q).unwrap());
    let job = FilterJob::spawn(data.clone(), layout.clone(), filter.clone(), || {});
    let mut got = Vec::new();
    loop {
        let done = job.is_finished();
        got.extend(job.poll_matches());
        if done {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(got
        .windows(2)
        .all(|w| w[0].range.start < w[1].range.start && w[0].index < w[1].index));
    assert_eq!(got.len() as u64, job.matched());
    assert_eq!(job.records(), Some(60_000));
    assert_eq!(
        got.iter().map(|m| m.range.start).collect::<Vec<_>>(),
        brute(&data, &layout, q)
    );
    assert_eq!(got, collect_matches(&*data, &layout, &filter));
}

#[test]
fn analysis_job_publishes_schema() {
    let data = Arc::new(ndjson(80_000, false));
    let job = AnalysisJob::spawn(data, Mode::Lines, None, || {});
    wait(|| job.is_finished());
    assert_eq!(job.stage(), Stage::Done);
    let s = job.schema().unwrap();
    assert!(s.complete);
    assert_eq!(s.records, 80_002);
    assert_eq!(s.errors, 0);
    let p = |x: &str| myedit_json::parse_path(x).unwrap();
    assert!(s.presence(&p(".addr.city")).unwrap() > 0.99);
    let city = s.node(&p(".addr.city")).unwrap();
    assert_eq!(city.stats.top_values(5).len(), 3);
    assert!(s.node(&p(".nested[][].a")).is_some());

    let sample = AnalysisJob::spawn(
        Arc::new(ndjson(80_000, false)),
        Mode::Lines,
        Some(1 << 20),
        || {},
    );
    wait(|| sample.is_finished());
    let s = sample.schema().unwrap();
    assert!(!s.complete);
    assert!(s.records > 1000 && s.records < 80_000, "{}", s.records);
}

#[test]
fn export_round_trip() {
    let recs: Vec<String> = (0..30_000).map(record).collect();
    let data = Arc::new(array_doc(&recs, true));
    let layout = Arc::new(Layout::build(&*data, Mode::Document, &Control::default()).unwrap());
    let filter = Arc::new(Filter::parse(".name == \"Eva\"").unwrap());
    let dir = std::env::temp_dir();
    for (fmt, name) in [
        (ExportFormat::JsonArray, "myedit-json-test.json"),
        (ExportFormat::JsonLines, "myedit-json-test.jsonl"),
    ] {
        let path = dir.join(format!("{}-{name}", std::process::id()));
        let job = ExportJob::spawn(
            data.clone(),
            layout.clone(),
            filter.clone(),
            fmt,
            path.clone(),
            || {},
        );
        let mut res = None;
        wait(|| {
            res = job.take_result();
            res.is_some()
        });
        assert_eq!(res.unwrap().unwrap(), 6000);
        let out = std::fs::read(&path).unwrap();
        let vals: Vec<Value> = match fmt {
            ExportFormat::JsonArray => serde_json::from_slice(&out).unwrap(),
            ExportFormat::JsonLines => out
                .split(|&b| b == b'\n')
                .filter(|l| !l.is_empty())
                .map(|l| serde_json::from_slice(l).unwrap())
                .collect(),
            other => unreachable!("{other:?}"),
        };
        assert_eq!(vals.len(), 6000);
        assert!(vals.iter().all(|v| v["name"] == "Eva"));
        let ids: Vec<i64> = vals.iter().map(|v| v["id"].as_i64().unwrap()).collect();
        assert!(ids.windows(2).all(|w| w[0] < w[1]));
        let _ = std::fs::remove_file(&path);
    }
}

#[test]
fn snapshot_source() {
    let mut doc = myedit_core::Document::from_text("{\"a\":1}\n{\"a\":2}\n");
    doc.insert(0, "{\"a\":0}\n").unwrap();
    let snap = doc.snapshot();
    let layout = Layout::build(&snap, Mode::Lines, &Control::default()).unwrap();
    let hits = collect_matches(&snap, &layout, &Filter::parse(".a <= 1").unwrap());
    assert_eq!(hits.iter().map(|m| m.line).collect::<Vec<_>>(), vec![0, 1]);
}

#[test]
fn literal_fast_path_finds_escaped_records() {
    // Chunks where the only matches spell the key/value with escapes, so the
    // literal never appears verbatim.
    let mut s = String::new();
    let mut want = Vec::new();
    for i in 0..400_000 {
        if i % 100_000 == 123 {
            want.push(s.len() as u64);
            s.push_str(&format!(r#"{{"id":{i},"n\u0061me":"\u0041na"}}"#));
            s.push('\n');
        } else {
            s.push_str(&format!("{{\"id\":{i},\"x\":\"padding padding\"}}\n"));
        }
    }
    let data = s.into_bytes();
    assert!(data.len() as u64 > 3 * CHUNK);
    let layout = Layout::build(&data, Mode::Lines, &Control::default()).unwrap();
    let f = Filter::parse(".name == \"Ana\"").unwrap();
    let got: Vec<u64> = collect_matches(&data, &layout, &f)
        .iter()
        .map(|m| m.range.start)
        .collect();
    assert_eq!(got, want);
}

#[test]
fn filter_job_delivers_at_most_its_limit_and_keeps_counting() {
    let recs: Vec<String> = (0..60_000).map(record).collect();
    let data = Arc::new(array_doc(&recs, false));
    let layout = Arc::new(Layout::build(&*data, Mode::Document, &Control::default()).unwrap());
    let filter = Arc::new(Filter::parse("exists(.)").unwrap());
    // Nobody polls while it runs: the channel must still hold at most 1000.
    let job =
        FilterJob::spawn_with_limit(data.clone(), layout.clone(), filter.clone(), 1000, || {});
    wait(|| job.is_finished());
    let got = job.poll_matches();
    assert_eq!(got.len(), 1000);
    assert_eq!(job.matched(), 60_000);
    assert_eq!(got, collect_matches(&*data, &layout, &filter)[..1000]);
    assert!(job.poll_matches().is_empty());
}

#[test]
fn filter_job_reports_deep_nesting_apart_from_invalid_json() {
    let deep = format!("{}1{}", "[".repeat(600), "]".repeat(600));
    let data = Arc::new(format!("{{\"a\":1}}\n{deep}\n{{oops\n{{\"a\":2}}\n").into_bytes());
    let layout = Arc::new(Layout::build(&*data, Mode::Lines, &Control::default()).unwrap());
    let job = FilterJob::spawn(
        data.clone(),
        layout,
        Arc::new(Filter::parse("exists(.)").unwrap()),
        || {},
    );
    wait(|| job.is_finished());
    assert_eq!(job.poll_matches().len(), 2);
    assert_eq!((job.matched(), job.errors(), job.too_deep()), (2, 1, 1));
}
