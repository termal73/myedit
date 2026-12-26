//! The folder walk and the streaming of results.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ignore::{WalkBuilder, WalkState};
use myedit_core::Matcher;

use crate::filter::Globs;
use crate::scan::{scan_file, Scanned, Scratch};
use crate::{FileResult, GrepOptions};

/// Results waiting for the consumer before the workers block.
const CHANNEL_CAP: usize = 256;
/// Errors reported individually; the rest are only counted.
const MAX_ERROR_EVENTS: u64 = 200;

/// Live counters of a running search.
#[derive(Default)]
pub struct Progress {
    pub files_scanned: AtomicU64,
    pub files_matched: AtomicU64,
    pub matches: AtomicU64,
    pub bytes: AtomicU64,
    pub skipped_binary: AtomicU64,
    pub skipped_large: AtomicU64,
    pub errors: AtomicU64,
}

/// Final figures, sent as the last event.
#[derive(Clone, Debug, Default)]
pub struct GrepSummary {
    pub files_scanned: u64,
    pub files_matched: u64,
    pub matches: u64,
    pub skipped_binary: u64,
    pub skipped_large: u64,
    pub errors: u64,
    pub cancelled: bool,
    pub elapsed: Duration,
}

pub enum GrepEvent {
    /// A file with matches.
    File(FileResult),
    /// A file or folder that could not be read.
    Error { path: PathBuf, message: String },
    /// The search ended (always the last event).
    Done(GrepSummary),
}

/// A running folder search. Dropping it cancels it.
pub struct GrepSearch {
    rx: Receiver<GrepEvent>,
    progress: Arc<Progress>,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

struct Ctx {
    root: PathBuf,
    matcher: Matcher,
    include: Globs,
    exclude: Globs,
    max_size: u64,
    cap: usize,
    read_mode: myedit_core::ReadMode,
    after: Option<std::time::SystemTime>,
    before: Option<std::time::SystemTime>,
    progress: Arc<Progress>,
    cancel: Arc<AtomicBool>,
}

fn send(tx: &SyncSender<GrepEvent>, cancel: &AtomicBool, mut ev: GrepEvent) -> bool {
    loop {
        match tx.try_send(ev) {
            Ok(()) => return true,
            Err(TrySendError::Disconnected(_)) => {
                cancel.store(true, Ordering::Relaxed);
                return false;
            }
            Err(TrySendError::Full(e)) => {
                if cancel.load(Ordering::Relaxed) {
                    return false;
                }
                ev = e;
                thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

fn rel<'a>(root: &Path, p: &'a Path) -> &'a Path {
    p.strip_prefix(root).unwrap_or(p)
}

impl GrepSearch {
    /// Starts searching; fails (with a Spanish message) for an invalid
    /// pattern, glob or folder.
    pub fn start(opts: GrepOptions) -> Result<GrepSearch, String> {
        let matcher = opts.query.compile().map_err(|e| e.spanish())?;
        if !opts.root.is_dir() {
            return Err(format!("«{}» no es una carpeta", opts.root.display()));
        }
        let include = Globs::parse(&opts.include)?;
        let exclude = Globs::parse(&opts.exclude)?;
        let progress = Arc::new(Progress::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let ctx = Arc::new(Ctx {
            root: opts.root.clone(),
            matcher,
            include,
            exclude,
            max_size: opts.max_file_size,
            cap: opts.max_hits_per_file.max(1),
            read_mode: opts.read_mode,
            after: opts.modified_after,
            before: opts.modified_before,
            progress: Arc::clone(&progress),
            cancel: Arc::clone(&cancel),
        });
        let (tx, rx) = mpsc::sync_channel(CHANNEL_CAP);
        let handle = thread::Builder::new()
            .name("myedit-grep".into())
            .spawn(move || run(opts, ctx, tx))
            .map_err(|e| e.to_string())?;
        Ok(GrepSearch {
            rx,
            progress,
            cancel,
            handle: Some(handle),
        })
    }

    /// The event stream (the last event is [`GrepEvent::Done`]).
    pub fn events(&self) -> &Receiver<GrepEvent> {
        &self.rx
    }

    pub fn progress(&self) -> &Progress {
        &self.progress
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Waits for the end and returns every file result and the summary
    /// (convenience for tests and tools).
    pub fn collect(self) -> (Vec<FileResult>, GrepSummary) {
        let mut files = Vec::new();
        let mut summary = GrepSummary::default();
        while let Ok(ev) = self.rx.recv() {
            match ev {
                GrepEvent::File(f) => files.push(f),
                GrepEvent::Error { .. } => {}
                GrepEvent::Done(s) => {
                    summary = s;
                    break;
                }
            }
        }
        (files, summary)
    }
}

impl Drop for GrepSearch {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        // Unblock workers waiting on a full channel.
        if let Some(h) = self.handle.take() {
            while !h.is_finished() {
                while self.rx.try_recv().is_ok() {}
                thread::sleep(Duration::from_millis(1));
            }
            let _ = h.join();
        }
    }
}

fn run(opts: GrepOptions, ctx: Arc<Ctx>, tx: SyncSender<GrepEvent>) {
    let t0 = Instant::now();
    let mut wb = WalkBuilder::new(&opts.root);
    let git = opts.respect_gitignore;
    wb.hidden(!opts.include_hidden)
        .ignore(git)
        .git_ignore(git)
        // `.git/info/exclude` is not read: finding it means following the
        // `gitdir:` of a `.git` file, which may name a network share.
        .git_exclude(false)
        .git_global(false)
        .parents(git)
        .require_git(false)
        .follow_links(false)
        .threads(opts.threads);
    {
        let ctx = Arc::clone(&ctx);
        wb.filter_entry(move |e| {
            if e.depth() == 0 || ctx.exclude.is_empty() {
                return true;
            }
            let name = e.file_name().to_string_lossy();
            !ctx.exclude.matches(&name, rel(&ctx.root, e.path()))
        });
    }
    wb.build_parallel().run(|| {
        let ctx = Arc::clone(&ctx);
        let tx = tx.clone();
        let m = ctx.matcher.clone();
        let mut scratch = Scratch::default();
        Box::new(move |res| {
            if ctx.cancel.load(Ordering::Relaxed) {
                return WalkState::Quit;
            }
            let entry = match res {
                Ok(e) => e,
                Err(e) => {
                    let n = ctx.progress.errors.fetch_add(1, Ordering::Relaxed);
                    if n < MAX_ERROR_EVENTS {
                        let ev = GrepEvent::Error {
                            path: PathBuf::new(),
                            message: e.to_string(),
                        };
                        if !send(&tx, &ctx.cancel, ev) {
                            return WalkState::Quit;
                        }
                    }
                    return WalkState::Continue;
                }
            };
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                return WalkState::Continue;
            }
            let path = entry.path();
            if !ctx.include.is_empty() {
                let name = entry.file_name().to_string_lossy();
                if !ctx.include.matches(&name, rel(&ctx.root, path)) {
                    return WalkState::Continue;
                }
            }
            let md = match entry.metadata() {
                Ok(m) => m,
                Err(e) => {
                    return report_error(&ctx, &tx, path, e.to_string());
                }
            };
            if ctx.after.is_some() || ctx.before.is_some() {
                // Date filters: a file without a modification time is out.
                let Ok(t) = md.modified() else {
                    return WalkState::Continue;
                };
                if ctx.after.is_some_and(|a| t < a) || ctx.before.is_some_and(|b| t > b) {
                    return WalkState::Continue;
                }
            }
            let size = md.len();
            ctx.progress.files_scanned.fetch_add(1, Ordering::Relaxed);
            if ctx.max_size > 0 && size > ctx.max_size {
                ctx.progress.skipped_large.fetch_add(1, Ordering::Relaxed);
                return WalkState::Continue;
            }
            if size == 0 {
                return WalkState::Continue;
            }
            ctx.progress.bytes.fetch_add(size, Ordering::Relaxed);
            match scan_file(
                path,
                size,
                &m,
                ctx.cap,
                ctx.read_mode,
                &ctx.cancel,
                &mut scratch,
            ) {
                Ok(Scanned::Binary) => {
                    ctx.progress.skipped_binary.fetch_add(1, Ordering::Relaxed);
                    WalkState::Continue
                }
                Ok(Scanned::Text {
                    encoding,
                    count,
                    hits,
                    truncated,
                }) => {
                    if count == 0 {
                        return WalkState::Continue;
                    }
                    ctx.progress.files_matched.fetch_add(1, Ordering::Relaxed);
                    ctx.progress.matches.fetch_add(count, Ordering::Relaxed);
                    let ev = GrepEvent::File(FileResult {
                        path: path.to_path_buf(),
                        size,
                        modified: md.modified().ok(),
                        encoding: encoding.name().to_string(),
                        count,
                        hits,
                        truncated,
                    });
                    if send(&tx, &ctx.cancel, ev) {
                        WalkState::Continue
                    } else {
                        WalkState::Quit
                    }
                }
                Err(e) if ctx.cancel.load(Ordering::Relaxed) => {
                    let _ = e;
                    WalkState::Quit
                }
                Err(e) => report_error(&ctx, &tx, path, e.to_string()),
            }
        })
    });
    let p = &ctx.progress;
    let summary = GrepSummary {
        files_scanned: p.files_scanned.load(Ordering::Relaxed),
        files_matched: p.files_matched.load(Ordering::Relaxed),
        matches: p.matches.load(Ordering::Relaxed),
        skipped_binary: p.skipped_binary.load(Ordering::Relaxed),
        skipped_large: p.skipped_large.load(Ordering::Relaxed),
        errors: p.errors.load(Ordering::Relaxed),
        cancelled: ctx.cancel.load(Ordering::Relaxed),
        elapsed: t0.elapsed(),
    };
    send(&tx, &AtomicBool::new(false), GrepEvent::Done(summary));
}

fn report_error(ctx: &Ctx, tx: &SyncSender<GrepEvent>, path: &Path, message: String) -> WalkState {
    let n = ctx.progress.errors.fetch_add(1, Ordering::Relaxed);
    if n < MAX_ERROR_EVENTS {
        let ev = GrepEvent::Error {
            path: path.to_path_buf(),
            message,
        };
        if !send(tx, &ctx.cancel, ev) {
            return WalkState::Quit;
        }
    }
    WalkState::Continue
}
