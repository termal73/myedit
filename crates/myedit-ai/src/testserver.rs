//! Scripted HTTP server on 127.0.0.1 for the tests (never a real API).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

pub fn sse(event: &str, data: &str) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

pub struct MockServer {
    pub url: String,
    reqs: Arc<Mutex<Vec<String>>>,
}

impl MockServer {
    /// Answers the i-th request with `responses[i]` (status, content type,
    /// body), then stops accepting.
    pub fn start(responses: Vec<(u16, String, String)>) -> MockServer {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", l.local_addr().expect("addr"));
        let reqs = Arc::new(Mutex::new(Vec::new()));
        let r2 = reqs.clone();
        std::thread::spawn(move || {
            for (status, ctype, body) in responses {
                let Ok((mut s, _)) = l.accept() else { return };
                let mut r = BufReader::new(s.try_clone().expect("clone"));
                let mut head = String::new();
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                    head += &line;
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut b = vec![0; len];
                let _ = r.read_exact(&mut b);
                r2.lock().unwrap().push(head + &String::from_utf8_lossy(&b));
                let resp = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: {ctype}\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });
        MockServer { url, reqs }
    }

    pub fn requests(&self) -> Vec<String> {
        self.reqs.lock().unwrap().clone()
    }
}
