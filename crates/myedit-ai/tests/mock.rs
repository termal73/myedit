//! Streaming client against a local mock HTTP server (never the real API).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::thread;

use myedit_ai::{build_request, stream, Connection, Event, Input, Provider, Task, DEFAULT_MODEL};

/// Serves one request with `status` and `body`; returns the base URL and a
/// receiver with the raw request (headers + body).
fn serve_once(
    status: &'static str,
    ctype: &'static str,
    body: String,
) -> (String, mpsc::Receiver<String>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let mut head = String::new();
        let mut len = 0usize;
        loop {
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = v.trim().parse().unwrap();
            }
            head += &line;
            if line == "\r\n" {
                break;
            }
        }
        let mut b = vec![0; len];
        r.read_exact(&mut b).unwrap();
        tx.send(head + &String::from_utf8(b).unwrap()).unwrap();
        let resp = format!(
            "HTTP/1.1 {status}\r\ncontent-type: {ctype}\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        s.write_all(resp.as_bytes()).unwrap();
    });
    (url, rx)
}

fn sse(events: &[(&str, &str)]) -> String {
    events
        .iter()
        .map(|(e, d)| format!("event: {e}\ndata: {d}\n\n"))
        .collect()
}

const KEY: &str = "sk-ant-mock-0123456789abcdefghij";

fn claude(url: &str) -> Box<dyn Provider> {
    Connection::anthropic(DEFAULT_MODEL).provider(url, Some(KEY.into()))
}

#[test]
fn streams_text_and_sends_headers() {
    let body = sse(&[
        (
            "message_start",
            r#"{"type":"message_start","message":{"id":"m"}}"#,
        ),
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
        ),
        ("ping", r#"{"type":"ping"}"#),
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Hola"}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":", mundo\n"}}"#,
        ),
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ]);
    let (url, rx) = serve_once("200 OK", "text/event-stream", body);
    let req = build_request(
        &Task::Explain,
        &Input {
            selection: "let x = 1;".into(),
            ..Default::default()
        },
        DEFAULT_MODEL,
    )
    .unwrap();
    let mut text = String::new();
    let mut working = 0;
    let done = stream(&*claude(&url), &req, &AtomicBool::new(false), |e| match e {
        Event::Text(t) => text += &t,
        Event::Working => working += 1,
    })
    .unwrap();
    assert_eq!(text, "Hola, mundo\n");
    assert!(working >= 1);
    assert_eq!(done.stop_reason.as_deref(), Some("end_turn"));
    assert!(!done.cancelled);
    let raw = rx.recv().unwrap();
    let lower = raw.to_ascii_lowercase();
    assert!(raw.starts_with("POST /v1/messages "), "{raw}");
    assert!(lower.contains(&format!("x-api-key: {}", KEY.to_ascii_lowercase())));
    assert!(lower.contains("anthropic-version: 2026-10-21"));
    assert!(lower.contains("anthropic-beta: server-side-fallback-2026-07-01"));
    assert!(raw.contains("\"stream\":true"));
    assert!(raw.contains("let x = 1;"));
    assert!(raw.contains("claude-sonnet-5-5"));
}

#[test]
fn http_errors_do_not_leak_the_key() {
    let (url, _rx) = serve_once(
        "401 Unauthorized",
        "application/json",
        r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#
            .into(),
    );
    let req = build_request(
        &Task::Spelling,
        &Input {
            selection: "ola".into(),
            ..Default::default()
        },
        "claude-haiku-5-5",
    )
    .unwrap();
    let e = stream(&*claude(&url), &req, &AtomicBool::new(false), |_| {}).unwrap_err();
    assert!(e.0.contains("401"), "{e}");
    assert!(!e.0.contains(KEY));
}

#[test]
fn stream_errors_and_refusals() {
    let body = sse(&[(
        "error",
        r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
    )]);
    let (url, _rx) = serve_once("200 OK", "text/event-stream", body);
    let req = build_request(
        &Task::Explain,
        &Input {
            selection: "x".into(),
            ..Default::default()
        },
        DEFAULT_MODEL,
    )
    .unwrap();
    let e = stream(&*claude(&url), &req, &AtomicBool::new(false), |_| {}).unwrap_err();
    assert!(e.0.contains("sobrecargado"), "{e}");

    let body = sse(&[
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"refusal"}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ]);
    let (url, _rx) = serve_once("200 OK", "text/event-stream", body);
    let d = stream(&*claude(&url), &req, &AtomicBool::new(false), |_| {}).unwrap();
    assert_eq!(
        myedit_ai::stop_note(d.stop_reason.as_deref()),
        Some("La IA ha rechazado la petición.")
    );
}

#[test]
fn cancel_stops_before_reading() {
    let (url, _rx) = serve_once("200 OK", "text/event-stream", sse(&[("ping", "{}")]));
    let req = build_request(
        &Task::Explain,
        &Input {
            selection: "x".into(),
            ..Default::default()
        },
        DEFAULT_MODEL,
    )
    .unwrap();
    let d = stream(&*claude(&url), &req, &AtomicBool::new(true), |_| {}).unwrap();
    assert!(d.cancelled);
}
