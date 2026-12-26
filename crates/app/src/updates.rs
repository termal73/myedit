//! Glue between the egui app and `myedit-update`: background checks and
//! downloads whose results come back through a channel.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::Context;
use myedit_update::{CheckStatus, UpdateError, UpdateInfo};

const CURRENT: &str = env!("CARGO_PKG_VERSION");
const RECHECK: Duration = Duration::from_secs(6 * 3600);

enum Event {
    Checked {
        manual: bool,
        result: Result<CheckStatus, UpdateError>,
    },
    Downloaded(Result<PathBuf, UpdateError>),
}

/// Something the app must tell the user about or act on.
pub enum Outcome {
    /// Manual check: already on the latest version.
    UpToDate,
    /// Manual check: no answer from the server.
    Unreachable,
    /// Manual check: the response could not be verified.
    CheckFailed,
    /// The download finished and is ready to be applied.
    Downloaded(PathBuf),
    DownloadFailed(String),
}

/// Only `https://` links are handed to the desktop opener: the URL comes
/// from the (signed) manifest, but `xdg-open` would also open local files
/// or `file://`/custom-scheme handlers.
fn is_web_url(url: &str) -> bool {
    url.strip_prefix("https://")
        .is_some_and(|rest| !rest.is_empty() && !rest.starts_with('/'))
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Opens `url` in the default browser, best effort (only used where the app
/// cannot install updates itself: Linux outside an AppImage).
pub fn open_in_browser(url: &str) {
    if !is_web_url(url) {
        return;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open")
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    let _ = url;
}

pub struct Download {
    pub progress: Arc<AtomicU64>,
    pub cancel: Arc<AtomicBool>,
}

pub struct Updates {
    tx: Sender<Event>,
    rx: Receiver<Event>,
    pub available: Option<UpdateInfo>,
    /// Version whose notice the user closed (a newer one shows again).
    dismissed: Option<String>,
    pub download: Option<Download>,
    /// Downloaded file of `available`, kept in case the user cancels midway.
    pub ready: Option<PathBuf>,
    checking: bool,
    next_check: Instant,
}

impl Updates {
    pub fn new() -> Updates {
        myedit_update::cleanup_old();
        let (tx, rx) = channel();
        Updates {
            tx,
            rx,
            available: None,
            dismissed: None,
            download: None,
            ready: None,
            checking: false,
            next_check: Instant::now(),
        }
    }

    /// The notice is shown for a known update the user has not dismissed.
    pub fn notice_visible(&self) -> bool {
        self.download.is_some()
            || self
                .available
                .as_ref()
                .is_some_and(|i| self.dismissed.as_deref() != Some(&i.version))
    }

    pub fn dismiss(&mut self) {
        self.dismissed = self.available.as_ref().map(|i| i.version.clone());
    }

    pub fn busy(&self) -> bool {
        self.checking || self.download.is_some()
    }

    /// Checks right away on the next `poll` (used when the setting is turned on).
    pub fn check_soon(&mut self) {
        self.next_check = Instant::now();
    }

    pub fn check(&mut self, ctx: &Context, manual: bool) {
        if self.checking {
            return;
        }
        self.checking = true;
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        let spawned = std::thread::Builder::new()
            .name("update-check".into())
            .spawn(move || {
                let result = myedit_update::check_status(CURRENT);
                let _ = tx.send(Event::Checked { manual, result });
                ctx.request_repaint();
            });
        if spawned.is_err() {
            self.checking = false;
        }
    }

    pub fn start_download(&mut self, ctx: &Context) {
        let Some(info) = self.available.clone() else {
            return;
        };
        if self.download.is_some() {
            return;
        }
        let dl = Download {
            progress: Arc::new(AtomicU64::new(0)),
            cancel: Arc::new(AtomicBool::new(false)),
        };
        let (progress, cancel, tx, ctx) = (
            dl.progress.clone(),
            dl.cancel.clone(),
            self.tx.clone(),
            ctx.clone(),
        );
        let spawned = std::thread::Builder::new()
            .name("update-download".into())
            .spawn(move || {
                let result = myedit_update::download(
                    &info,
                    |done, _| progress.store(done, Ordering::Relaxed),
                    &cancel,
                );
                let _ = tx.send(Event::Downloaded(result));
                ctx.request_repaint();
            });
        if spawned.is_ok() {
            self.download = Some(dl);
        }
    }

    pub fn cancel_download(&self) {
        if let Some(d) = &self.download {
            d.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Runs the periodic check (when `auto`) and drains thread results.
    pub fn poll(&mut self, ctx: &Context, auto: bool) -> Vec<Outcome> {
        if auto {
            let now = Instant::now();
            if now >= self.next_check {
                self.next_check = now + RECHECK;
                if self.available.is_none() && self.download.is_none() {
                    self.check(ctx, false);
                }
            }
            ctx.request_repaint_after(self.next_check.saturating_duration_since(now));
        }
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                Event::Checked { manual, result } => {
                    self.checking = false;
                    match result {
                        Ok(CheckStatus::Available(info)) => {
                            if manual {
                                self.dismissed = None;
                            }
                            if self.available.as_ref().map(|i| &i.version) != Some(&info.version) {
                                self.ready = None;
                            }
                            self.available = Some(info);
                        }
                        Ok(CheckStatus::UpToDate) if manual => out.push(Outcome::UpToDate),
                        Ok(CheckStatus::Unreachable) if manual => out.push(Outcome::Unreachable),
                        Ok(_) => {}
                        Err(e) => {
                            eprintln!("My Edit: update check failed: {e}");
                            if manual {
                                out.push(Outcome::CheckFailed);
                            }
                        }
                    }
                }
                Event::Downloaded(result) => {
                    self.download = None;
                    match result {
                        Ok(p) => {
                            self.ready = Some(p.clone());
                            out.push(Outcome::Downloaded(p));
                        }
                        Err(UpdateError::Cancelled) => {}
                        Err(e) => out.push(Outcome::DownloadFailed(e.to_string())),
                    }
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::is_web_url;

    #[test]
    fn only_https_links_reach_the_desktop_opener() {
        assert!(is_web_url(
            "https://edit.example/dl/MyEdit-latest-x86_64.AppImage"
        ));
        for bad in [
            "http://edit.example/x",
            "file:///etc/passwd",
            "/home/u/evil.desktop",
            "https://",
            "https:///etc/passwd",
            "javascript:alert(1)",
            "https://a b",
            "HTTPS://x",
            "",
        ] {
            assert!(!is_web_url(bad), "{bad}");
        }
    }
}
