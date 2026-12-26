//! The integrated web panel's model, without any UI: addresses, history and
//! page loading. Pages are read as text and shown through the Markdown
//! renderer of the preview (HTML → Markdown with [`crate::markup`]): no
//! scripts, styles, forms or cookies, so nothing a page contains runs.
//!
//! `http`/`https` pages are fetched on a worker thread with a timeout and a
//! size cap; `file:` addresses and plain paths are read from disk.

use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Largest page read (bytes): the rest is cut.
pub const MAX_PAGE: u64 = 8 << 20;
/// Time allowed for a whole request.
const TIMEOUT: Duration = Duration::from_secs(20);

/// A loaded page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    /// Final address (after redirects).
    pub url: String,
    pub title: String,
    /// What the panel renders.
    pub markdown: String,
    /// The text as received (for "ver código fuente").
    pub source: String,
    /// Cut at [`MAX_PAGE`].
    pub truncated: bool,
}

/// Turns what the user typed into an address: URLs as they are, existing
/// paths as `file:` URLs, anything else with a dot as `https://`.
pub fn normalize(input: &str) -> Option<String> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(u) = url::Url::parse(s) {
        // "C:\x" parses with scheme "c": a path, not a URL.
        if u.scheme().len() > 1 {
            return Some(u.to_string());
        }
    }
    let p = Path::new(s);
    if p.is_absolute() && (myedit_lsp::remote::is_remote(p) || p.exists()) {
        return url::Url::from_file_path(p).ok().map(|u| u.to_string());
    }
    if !s.contains(char::is_whitespace) && s.contains('.') {
        return url::Url::parse(&format!("https://{s}"))
            .ok()
            .map(|u| u.to_string());
    }
    None
}

/// `href` relative to page `base` (`None` when it cannot be followed:
/// `javascript:`, `mailto:`, unparsable).
pub fn resolve(base: Option<&str>, href: &str) -> Option<String> {
    let href = href.trim();
    let u = match base.and_then(|b| url::Url::parse(b).ok()) {
        Some(b) => b.join(href).ok()?,
        None => url::Url::parse(href).ok()?,
    };
    matches!(u.scheme(), "http" | "https" | "file").then(|| u.to_string())
}

/// Whether two addresses are the same page (an anchor only scrolls).
pub fn same_page(a: &str, b: &str) -> bool {
    let strip = |s: &str| s.split('#').next().unwrap_or("").to_string();
    strip(a) == strip(b)
}

/// Back / forward history.
#[derive(Debug, Default)]
pub struct History {
    back: Vec<String>,
    fwd: Vec<String>,
    pub current: Option<String>,
}

impl History {
    /// A new page: the current one goes back, forward is forgotten.
    pub fn visit(&mut self, url: String) {
        if self.current.as_deref() == Some(url.as_str()) {
            return;
        }
        if let Some(c) = self.current.take() {
            self.back.push(c);
        }
        self.fwd.clear();
        self.current = Some(url);
    }

    pub fn can_back(&self) -> bool {
        !self.back.is_empty()
    }

    pub fn can_forward(&self) -> bool {
        !self.fwd.is_empty()
    }

    pub fn back(&mut self) -> Option<String> {
        let u = self.back.pop()?;
        if let Some(c) = self.current.replace(u.clone()) {
            self.fwd.push(c);
        }
        Some(u)
    }

    pub fn forward(&mut self) -> Option<String> {
        let u = self.fwd.pop()?;
        if let Some(c) = self.current.replace(u.clone()) {
            self.back.push(c);
        }
        Some(u)
    }
}

/// Text of the `<title>` of `html`.
pub fn title_of(html: &str) -> String {
    let re = regex::Regex::new(r"(?is)<title[^>]*>(.*?)</title>").expect("valid regex");
    re.captures(html)
        .and_then(|c| c.get(1))
        .map(|m| crate::markup::decode_entities(m.as_str().trim()))
        .unwrap_or_default()
}

/// Charset named by a `Content-Type` value or a `<meta>` of the page.
fn charset_of(
    content_type: &str,
    head: &[u8],
) -> Option<&'static myedit_core::encoding_rs::Encoding> {
    let find = |s: &str| {
        let i = s.to_ascii_lowercase().find("charset=")?;
        let rest = s[i + 8..].trim_start_matches(['"', '\'']);
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(rest.len());
        myedit_core::encoding_rs::Encoding::for_label(&rest.as_bytes()[..end])
    };
    find(content_type).or_else(|| {
        let n = head.len().min(4096);
        find(&String::from_utf8_lossy(&head[..n]))
    })
}

/// Decodes a page body: BOM, then the declared charset, then UTF-8.
pub fn decode(bytes: &[u8], content_type: &str) -> String {
    if let Some((enc, bom)) = myedit_core::encoding_rs::Encoding::for_bom(bytes) {
        return enc
            .decode_without_bom_handling(&bytes[bom..])
            .0
            .into_owned();
    }
    match charset_of(content_type, bytes) {
        Some(enc) => enc.decode_without_bom_handling(bytes).0.into_owned(),
        None => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// Whether a page is HTML (by type, extension or content).
fn is_html(url: &str, content_type: &str, text: &str) -> bool {
    let ct = content_type.to_ascii_lowercase();
    if ct.contains("html") {
        return true;
    }
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if path.ends_with(".html") || path.ends_with(".htm") || path.ends_with(".xhtml") {
        return true;
    }
    (ct.is_empty() || ct.starts_with("text/plain")) && crate::markup::looks_like_html(text)
}

fn is_markdown(url: &str) -> bool {
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    path.ends_with(".md") || path.ends_with(".markdown")
}

/// Builds the page for `text` received from `url`.
pub fn page_from(url: &str, content_type: &str, text: String, truncated: bool) -> Page {
    let (title, markdown) = if is_html(url, content_type, &text) {
        (title_of(&text), crate::markup::html_to_md(&text))
    } else if is_markdown(url) {
        let t = crate::markup::headings(&text)
            .first()
            .map(|h| h.1.clone())
            .unwrap_or_default();
        (t, text.clone())
    } else {
        // Plain text: shown as is.
        let fence = if text.contains("```") { "~~~~" } else { "```" };
        (String::new(), format!("{fence}\n{text}\n{fence}\n"))
    };
    Page {
        url: url.to_string(),
        title,
        markdown,
        source: text,
        truncated,
    }
}

fn read_capped(mut r: impl Read) -> std::io::Result<(Vec<u8>, bool)> {
    let mut v = Vec::new();
    r.by_ref().take(MAX_PAGE + 1).read_to_end(&mut v)?;
    let cut = v.len() as u64 > MAX_PAGE;
    v.truncate(MAX_PAGE as usize);
    Ok((v, cut))
}

/// Loads `url` (blocking: call it on a worker thread).
pub fn load(url: &str) -> Result<Page, String> {
    let u = url::Url::parse(url).map_err(|e| format!("Dirección no válida: {e}"))?;
    match u.scheme() {
        "file" => {
            let p = u
                .to_file_path()
                .map_err(|_| "Ruta de archivo no válida".to_string())?;
            let f = std::fs::File::open(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            let (bytes, cut) = read_capped(f).map_err(|e| e.to_string())?;
            Ok(page_from(url, "", decode(&bytes, ""), cut))
        }
        "http" | "https" => {
            let agent = ureq::AgentBuilder::new()
                .timeout(TIMEOUT)
                .redirects(8)
                .user_agent(concat!("MyEdit/", env!("CARGO_PKG_VERSION")))
                .build();
            let resp = agent.get(url).call().map_err(|e| match e {
                ureq::Error::Status(code, r) => format!("{code} {}", r.status_text()),
                e => e.to_string(),
            })?;
            let final_url = resp.get_url().to_string();
            let ct = resp.header("content-type").unwrap_or("").to_string();
            let low = ct.to_ascii_lowercase();
            if !(low.is_empty()
                || low.starts_with("text/")
                || low.contains("html")
                || low.contains("xml")
                || low.contains("json"))
            {
                return Err(format!(
                    "La página es «{ct}»: el navegador integrado solo muestra texto (ábrela en el navegador del sistema)"
                ));
            }
            let (bytes, cut) = read_capped(resp.into_reader()).map_err(|e| e.to_string())?;
            Ok(page_from(&final_url, &ct, decode(&bytes, &ct), cut))
        }
        s => Err(format!("El navegador integrado no abre direcciones «{s}:»")),
    }
}

/// A page loading on a worker thread.
pub struct Loading {
    pub url: String,
    slot: Arc<Mutex<Option<Result<Page, String>>>>,
}

impl Loading {
    pub fn start(url: String, ctx: Option<eframe::egui::Context>) -> Loading {
        let slot = Arc::new(Mutex::new(None));
        let (s, u) = (slot.clone(), url.clone());
        std::thread::spawn(move || {
            let r = load(&u);
            if let Ok(mut g) = s.lock() {
                *g = Some(r);
            }
            if let Some(c) = ctx {
                c.request_repaint();
            }
        });
        Loading { url, slot }
    }

    /// The result once the worker is done.
    pub fn take(&self) -> Option<Result<Page, String>> {
        self.slot.lock().ok()?.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        assert_eq!(
            normalize("example.com/a").as_deref(),
            Some("https://example.com/a")
        );
        assert_eq!(
            normalize(" http://x.org ").as_deref(),
            Some("http://x.org/")
        );
        assert_eq!(normalize("hola mundo"), None);
        assert_eq!(normalize(""), None);
        let dir = std::env::temp_dir();
        let n = normalize(&dir.to_string_lossy()).unwrap();
        assert!(n.starts_with("file:///"), "{n}");
    }

    #[test]
    fn links_resolve_against_the_page() {
        let b = Some("https://a.org/doc/index.html");
        assert_eq!(
            resolve(b, "otra.html").as_deref(),
            Some("https://a.org/doc/otra.html")
        );
        assert_eq!(resolve(b, "/raiz").as_deref(), Some("https://a.org/raiz"));
        assert_eq!(
            resolve(b, "#sec").as_deref(),
            Some("https://a.org/doc/index.html#sec")
        );
        assert_eq!(resolve(b, "javascript:alert(1)"), None);
        assert_eq!(resolve(b, "mailto:x@y.z"), None);
        assert_eq!(resolve(None, "relativo.html"), None);
        assert!(same_page(
            "https://a.org/doc/index.html#sec",
            "https://a.org/doc/index.html"
        ));
    }

    #[test]
    fn history_goes_back_and_forward() {
        let mut h = History::default();
        h.visit("a".into());
        h.visit("b".into());
        h.visit("b".into());
        h.visit("c".into());
        assert_eq!(h.back().as_deref(), Some("b"));
        assert_eq!(h.back().as_deref(), Some("a"));
        assert!(!h.can_back());
        assert_eq!(h.forward().as_deref(), Some("b"));
        h.visit("d".into());
        assert!(!h.can_forward());
        assert_eq!(h.current.as_deref(), Some("d"));
        assert_eq!(h.back().as_deref(), Some("b"));
    }

    #[test]
    fn pages_decode_and_render() {
        assert_eq!(title_of("<html><TITLE> A &amp; B </TITLE>"), "A & B");
        let latin = myedit_core::encoding_rs::WINDOWS_1252.encode("año").0;
        assert_eq!(decode(&latin, "text/html; charset=windows-1252"), "año");
        let meta = [b"<meta charset=\"iso-8859-1\">".as_slice(), &latin].concat();
        assert!(decode(&meta, "").ends_with("año"));
        assert_eq!(decode("ñ".as_bytes(), ""), "ñ");
        let p = page_from(
            "file:///x/p.html",
            "",
            "<title>T</title><h1>Hola</h1><p>un <b>texto</b></p>".into(),
            false,
        );
        assert_eq!(p.title, "T");
        assert!(p.markdown.contains("# Hola"), "{}", p.markdown);
        assert!(p.markdown.contains("**texto**"), "{}", p.markdown);
        let t = page_from("https://x/a.txt", "text/plain", "a ``` b".into(), false);
        assert!(t.markdown.starts_with("~~~~\n"));
    }

    #[test]
    fn local_pages_load_without_network() {
        let dir = std::env::temp_dir().join(format!("myedit-web-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("p.html");
        std::fs::write(
            &p,
            "<title>Local</title><p>uno <a href=\"b.html\">b</a></p>",
        )
        .unwrap();
        let u = normalize(&p.to_string_lossy()).unwrap();
        let page = load(&u).unwrap();
        assert_eq!(page.title, "Local");
        assert!(!page.truncated);
        assert!(resolve(Some(&page.url), "b.html")
            .unwrap()
            .ends_with("/b.html"));
        assert!(load(&format!("{u}.no-existe")).is_err());
        assert!(load("ftp://x/y").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
