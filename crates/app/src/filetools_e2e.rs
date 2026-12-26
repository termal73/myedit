//! Test-only automation of the file tools (cargo feature `e2e`, never in
//! release builds). Everything happens inside the app: no synthetic global
//! input and no screen capture (the one screenshot comes from egui).
//!
//! * `MYEDIT_E2E_FILETOOLS_DIR`: output folder (enables the script). It
//!   creates its own test files there (a 3 GiB sparse file by default,
//!   `MYEDIT_E2E_FILETOOLS_GB` changes the size) and writes
//!   `filetools_log.txt` (one `PASS`/`FAIL` line per check, then
//!   `RESULT: PASS`/`RESULT: FAIL`), `checksums.txt` (for the script to
//!   compare with Get-FileHash) and `spell.bmp`.
//!
//! Covered: byte range of a multi-GB file opened read-only, edited in place
//! and written back; line range found by a forward scan; a range written
//! back with a different length; "Abrir avanzado"; split by lines, size,
//! parts and separator plus combine, compared by hash with the original;
//! checksums; verify after save (and a detected mismatch); statistics; the
//! spell checker (underline, suggestion, personal dictionary).

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui::{Context, Pos2, ViewportCommand};
use myedit_core::LoadState;
use myedit_filetools::hash::{hash_file, Algo};
use myedit_filetools::Progress;

use super::*;
use crate::app::e2e::save_bmp;

pub(in crate::app) struct E2e {
    dir: PathBuf,
    gb: u64,
    step: u32,
    at: Instant,
    started: Instant,
    log: String,
    failed: bool,
    tail_off: u64,
    big: PathBuf,
    mid: PathBuf,
    edit: PathBuf,
    oneline: PathBuf,
    parts: Vec<PathBuf>,
    tabs_before: usize,
}

impl E2e {
    pub(in crate::app) fn from_env() -> Option<E2e> {
        let dir = std::env::var("MYEDIT_E2E_FILETOOLS_DIR")
            .ok()
            .filter(|v| !v.is_empty())?;
        let gb = std::env::var("MYEDIT_E2E_FILETOOLS_GB")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(3);
        let dir = PathBuf::from(dir);
        Some(E2e {
            big: dir.join("big.txt"),
            mid: dir.join("mid.txt"),
            edit: dir.join("edit.txt"),
            oneline: dir.join("oneline.txt"),
            dir,
            gb,
            step: 0,
            at: Instant::now(),
            started: Instant::now(),
            log: String::new(),
            failed: false,
            tail_off: 0,
            parts: Vec::new(),
            tabs_before: 0,
        })
    }

    fn check(&mut self, ok: bool, what: impl Into<String>) {
        let what = what.into();
        self.log += &format!("{} {what}\n", if ok { "PASS" } else { "FAIL" });
        self.failed |= !ok;
    }

    fn next(&mut self) {
        self.step += 1;
        self.at = Instant::now();
    }

    fn waited(&self, ms: u64) -> bool {
        self.at.elapsed() >= Duration::from_millis(ms)
    }

    fn step_timeout(&self, secs: u64) -> bool {
        self.at.elapsed() >= Duration::from_secs(secs)
    }
}

fn read_at(path: &Path, off: u64, len: usize) -> Vec<u8> {
    let mut f = File::open(path).unwrap();
    f.seek(SeekFrom::Start(off)).unwrap();
    let mut b = vec![0u8; len];
    f.read_exact(&mut b).unwrap();
    b
}

fn sha256(path: &Path) -> String {
    hash_file(path, None, &[Algo::Sha256], &Progress::new())
        .map(|v| v[0].1.clone())
        .unwrap_or_default()
}

fn make_files(e: &mut E2e) -> std::io::Result<String> {
    fs::create_dir_all(&e.dir)?;
    // Big sparse file: 1000 head lines, a giant zero "line", then tail lines.
    let total = e.gb << 30;
    let mut f = File::create(&e.big)?;
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("fsutil")
            .args(["sparse", "setflag"])
            .arg(&e.big)
            .output();
    }
    let mut head = String::new();
    for i in 0..1000 {
        head += &format!("head line {i:04}\n");
    }
    f.write_all(head.as_bytes())?;
    f.set_len(total)?;
    e.tail_off = total - (total / 6).max(1 << 20); // far from both ends
    e.tail_off = e.tail_off.max(head.len() as u64 + 1024);
    let mut tail = String::new();
    for i in 0..200 {
        tail += &format!("tail line {i:04}\n");
    }
    f.seek(SeekFrom::Start(e.tail_off))?;
    f.write_all(tail.as_bytes())?;
    f.sync_all()?;
    drop(f);
    // 40 MB of lines.
    let mut w = std::io::BufWriter::new(File::create(&e.mid)?);
    for i in 0..1_000_000u32 {
        writeln!(w, "row {i:08} some filler text xx")?;
    }
    w.flush()?;
    drop(w);
    fs::write(&e.edit, "alpha\nbeta\ngamma\ndelta\nepsilon\n")?;
    fs::write(&e.oneline, "abcdefghij".repeat(500_000))?;
    Ok(format!(
        "files ready: big {} bytes (tail at {}), mid {} bytes",
        total,
        e.tail_off,
        fs::metadata(&e.mid)?.len()
    ))
}

impl MyEditApp {
    fn ft_idle(&self) -> bool {
        self.ft.job.is_none() && self.ft.verifies.is_empty()
    }

    fn ft_e2e_text(&self) -> String {
        let t = &self.tabs[self.active];
        t.doc.text(0..t.doc.byte_len()).into_owned()
    }

    /// Called every frame.
    pub(in crate::app) fn ft_e2e_step(&mut self, ctx: &Context) {
        if !self.ft.e2e_ready {
            self.ft.e2e = E2e::from_env();
            self.ft.e2e_ready = true;
        }
        let Some(mut e) = self.ft.e2e.take() else {
            return;
        };
        ctx.request_repaint_after(Duration::from_millis(30));
        if e.started.elapsed() > Duration::from_secs(600) {
            e.check(false, "global timeout");
            e.step = 99;
        }
        self.ft_e2e_run(ctx, &mut e);
        self.ft.e2e = Some(e);
    }

    fn finish(&mut self, ctx: &Context, e: &mut E2e) {
        e.log += if e.failed {
            "RESULT: FAIL\n"
        } else {
            "RESULT: PASS\n"
        };
        let _ = fs::write(e.dir.join("filetools_log.txt"), &e.log);
        // Unsaved scratch documents must not open the quit prompt.
        self.allow_close = true;
        ctx.send_viewport_cmd(ViewportCommand::Close);
        e.step = 1000;
    }

    fn ft_e2e_run(&mut self, ctx: &Context, e: &mut E2e) {
        match e.step {
            // ---- files -------------------------------------------------
            0 if e.waited(500) => {
                match make_files(e) {
                    Ok(m) => e.check(true, m),
                    Err(err) => {
                        e.check(false, format!("could not create files: {err}"));
                        return self.finish(ctx, e);
                    }
                }
                e.next();
            }
            // ---- A: byte range of the sparse file ------------------------
            1 => {
                let form = OpenRangeForm {
                    path: e.big.to_string_lossy().into_owned(),
                    by_lines: false,
                    start: (e.tail_off + 15).to_string(),
                    end: "75".into(),
                    by_length: true,
                    first_line: "1".into(),
                    line_count: String::new(),
                    read_only: true,
                };
                e.tabs_before = self.tabs.len();
                self.ft_start_range(&form);
                e.next();
            }
            2 if self.ft_idle()
                && matches!(self.tabs[self.active].doc.load_state(), LoadState::Ready) =>
            {
                let t = &self.tabs[self.active];
                let has = t.range.is_some();
                e.check(has, "byte range opened as a range tab");
                let text = self.ft_e2e_text();
                let want: String = (1..=5).map(|i| format!("tail line {i:04}\n")).collect();
                e.check(
                    text == want,
                    format!("range text is the tail lines 1-5 ({} bytes)", text.len()),
                );
                let t = &self.tabs[self.active];
                e.check(
                    t.lock_reason(false).is_some(),
                    "range is read-only by default",
                );
                let r = self.run_command(ctx, "file.range_edit");
                e.check(
                    r.is_ok() && self.tabs[self.active].lock_reason(false).is_none(),
                    "Permitir editar el rango unlocks it",
                );
                // Same-length edit: tail line 0001 -> ABCD.
                let t = &mut self.tabs[self.active];
                let r = t.doc.replace(10..14, "ABCD");
                e.check(r.is_ok(), "edited in the range tab");
                self.save_tab(self.active, false);
                e.next();
            }
            3 if self.ft_idle() && !self.tabs[self.active].doc.is_saving() && e.waited(500) => {
                let off = e.tail_off + 15;
                let got = read_at(&e.big, off, 15);
                e.check(
                    got == b"tail line ABCD\n",
                    format!("written back in place: {:?}", String::from_utf8_lossy(&got)),
                );
                let len = fs::metadata(&e.big).map(|m| m.len()).unwrap_or(0);
                e.check(
                    len == e.gb << 30,
                    format!("big file length unchanged ({len})"),
                );
                let before = read_at(&e.big, e.tail_off, 15);
                e.check(
                    before == b"tail line 0000\n",
                    "bytes before the range untouched",
                );
                let after = read_at(&e.big, off + 15, 15);
                e.check(
                    after == b"tail line 0002\n",
                    "bytes after the range untouched",
                );
                let head = read_at(&e.big, 0, 15);
                e.check(head == b"head line 0000\n", "head untouched");
                e.next();
            }
            // ---- B: line range ---------------------------------------------
            4 => {
                let form = OpenRangeForm {
                    path: e.big.to_string_lossy().into_owned(),
                    by_lines: true,
                    start: String::new(),
                    end: String::new(),
                    by_length: true,
                    first_line: "1002".into(),
                    line_count: "5".into(),
                    read_only: true,
                };
                e.tabs_before = self.tabs.len();
                self.ft_start_range(&form);
                e.next();
            }
            5 if self.ft_idle()
                && matches!(self.tabs[self.active].doc.load_state(), LoadState::Ready) =>
            {
                let text = self.ft_e2e_text();
                let want = "tail line ABCD\ntail line 0002\ntail line 0003\ntail line 0004\ntail line 0005\n";
                e.check(
                    text == want,
                    format!(
                        "line range 1002-1006 found by scan across the zero gap: {:?}",
                        &text[..text.len().min(40)]
                    ),
                );
                let r = self.tabs[self.active]
                    .range
                    .as_ref()
                    .map(|r| r.range.clone());
                e.check(
                    r == Some(e.tail_off + 15..e.tail_off + 15 + 75),
                    format!("line range maps to bytes {r:?}"),
                );
                e.next();
            }
            6 => {
                // A range past the end of the file: an error, no new tab.
                let n = self.tabs.len();
                let form = OpenRangeForm {
                    path: e.big.to_string_lossy().into_owned(),
                    by_lines: true,
                    start: String::new(),
                    end: String::new(),
                    by_length: true,
                    first_line: "99000000".into(),
                    line_count: "5".into(),
                    read_only: true,
                };
                e.tabs_before = n;
                self.errors.clear();
                self.ft_start_range(&form);
                e.next();
            }
            7 if self.ft_idle() => {
                e.check(
                    self.tabs.len() == e.tabs_before && !self.errors.is_empty(),
                    format!("line past the end is rejected ({:?})", self.errors.front()),
                );
                self.errors.clear();
                e.next();
            }
            // ---- C: write back with a different length -------------------
            8 => {
                let form = OpenRangeForm {
                    path: e.edit.to_string_lossy().into_owned(),
                    by_lines: true,
                    start: String::new(),
                    end: String::new(),
                    by_length: true,
                    first_line: "2".into(),
                    line_count: "2".into(),
                    read_only: false,
                };
                self.ft_start_range(&form);
                e.next();
            }
            9 if self.ft_idle()
                && matches!(self.tabs[self.active].doc.load_state(), LoadState::Ready) =>
            {
                e.check(
                    self.ft_e2e_text() == "beta\ngamma\n",
                    format!("lines 2-3 of edit.txt: {:?}", self.ft_e2e_text()),
                );
                e.check(
                    self.tabs[self.active].lock_reason(false).is_none(),
                    "opened editable",
                );
                let t = &mut self.tabs[self.active];
                let n = t.doc.byte_len();
                let r = t.doc.replace(0..n, "BETA-A-LONGER-LINE\nNEW\n");
                e.check(r.is_ok(), "range replaced by longer text");
                self.save_tab(self.active, false);
                e.next();
            }
            10 if self.ft_idle() && !self.tabs[self.active].doc.is_saving() && e.waited(500) => {
                let got = fs::read_to_string(&e.edit).unwrap_or_default();
                e.check(
                    got == "alpha\nBETA-A-LONGER-LINE\nNEW\ndelta\nepsilon\n",
                    format!("original rewritten with the new range: {got:?}"),
                );
                let r = self.tabs[self.active]
                    .range
                    .as_ref()
                    .map(|r| r.range.clone());
                e.check(r == Some(6..29), format!("range updated to {r:?}"));
                // Second edit goes through the refreshed stamp.
                let t = &mut self.tabs[self.active];
                let r = t.doc.replace(0..4, "BETA");
                let _ = r;
                self.save_tab(self.active, false);
                e.next();
            }
            11 if self.ft_idle() && !self.tabs[self.active].doc.is_saving() && e.waited(500) => {
                let got = fs::read_to_string(&e.edit).unwrap_or_default();
                e.check(
                    got.starts_with("alpha\nBETA-A-LONGER-LINE\n"),
                    "second write-back works",
                );
                // Changing the original behind its back is refused.
                fs::write(&e.edit, "other\n").unwrap();
                let t = &mut self.tabs[self.active];
                let r = t.doc.replace(0..4, "BETX");
                let _ = r;
                self.errors.clear();
                self.save_tab(self.active, false);
                e.next();
            }
            12 if self.ft_idle() && !self.tabs[self.active].doc.is_saving() && e.waited(500) => {
                let got = fs::read_to_string(&e.edit).unwrap_or_default();
                e.check(got == "other\n", "a changed original is not overwritten");
                e.check(!self.errors.is_empty(), "…and the user is told");
                self.errors.clear();
                // Closing the tab removes the temp copy.
                let temp = self.tabs[self.active]
                    .range
                    .as_ref()
                    .map(|r| r.temp.clone());
                let idx = self.active;
                self.close_tab(idx);
                e.check(
                    temp.as_ref().is_some_and(|t| !t.exists()),
                    format!("closing the tab deletes the temp copy {temp:?}"),
                );
                e.next();
            }
            // ---- D: fixed-width view ---------------------------------------
            13 => {
                self.ft_start_advanced(&AdvancedForm {
                    path: e.oneline.to_string_lossy().into_owned(),
                    width: "100".into(),
                    macro_path: String::new(),
                });
                e.next();
            }
            14 if self.ft_idle()
                && matches!(self.tabs[self.active].doc.load_state(), LoadState::Ready)
                && self.tabs[self.active].doc.line_count().complete =>
            {
                let t = &self.tabs[self.active];
                let lc = t.doc.line_count();
                e.check(
                    lc.known == 50_000,
                    format!("5 MB in 100-byte lines = 50 000 lines (got {})", lc.known),
                );
                e.check(t.doc.line_len(0) == Some(100), "first line is 100 bytes");
                e.check(
                    t.lock_reason(false).is_some(),
                    "fixed-width view is read-only",
                );
                e.check(
                    fs::metadata(&e.oneline).map(|m| m.len()).unwrap_or(0) == 5_000_000,
                    "original untouched",
                );
                // Ctrl+S on it is refused, not saved over the temp copy.
                self.save_tab(self.active, false);
                e.check(
                    !self.tabs[self.active].doc.is_saving(),
                    "save is refused on a fixed-width view",
                );
                e.next();
            }
            // ---- E: split and combine ----------------------------------------
            15 => {
                let out = e.dir.join("split_lines");
                let mut f = SplitForm::new(Some(e.mid.clone()));
                f.out_dir = out.to_string_lossy().into_owned();
                f.kind = SplitKind::Lines;
                f.lines = "250000".into();
                self.ft_start_split(&f);
                e.next();
            }
            16 if self.ft_idle() => {
                let out = e.dir.join("split_lines");
                let mut names: Vec<PathBuf> = fs::read_dir(&out)
                    .map(|r| r.flatten().map(|x| x.path()).collect())
                    .unwrap_or_default();
                names.sort();
                e.check(
                    names.len() == 4,
                    format!("1 000 000 lines / 250 000 = 4 parts (got {})", names.len()),
                );
                e.check(
                    names
                        .first()
                        .is_some_and(|p| p.file_name().is_some_and(|n| n == "mid_001.txt")),
                    format!(
                        "part name pattern: {:?}",
                        names.first().and_then(|p| p.file_name())
                    ),
                );
                e.parts = names;
                self.dialog = None;
                // Combine them back.
                let mut c = CombineForm::new();
                c.files = e.parts.clone();
                c.output = e.dir.join("combined.txt").to_string_lossy().into_owned();
                c.open_result = false;
                c.ensure_newline = false;
                self.ft_start_combine(&c);
                e.next();
            }
            17 if self.ft_idle() => {
                let a = sha256(&e.mid);
                let b = sha256(&e.dir.join("combined.txt"));
                e.check(
                    !a.is_empty() && a == b,
                    format!(
                        "split + combine gives the original back (sha256 {})",
                        &a[..16.min(a.len())]
                    ),
                );
                // By size and by parts.
                let mut f = SplitForm::new(Some(e.mid.clone()));
                f.out_dir = e.dir.join("split_parts").to_string_lossy().into_owned();
                f.kind = SplitKind::Parts;
                f.parts = "7".into();
                self.ft_start_split(&f);
                e.next();
            }
            18 if self.ft_idle() => {
                let n = fs::read_dir(e.dir.join("split_parts"))
                    .map(|r| r.count())
                    .unwrap_or(0);
                e.check(n == 7, format!("split in 7 parts (got {n})"));
                self.dialog = None;
                let mut f = SplitForm::new(Some(e.mid.clone()));
                f.out_dir = e.dir.join("split_size").to_string_lossy().into_owned();
                f.kind = SplitKind::Size;
                f.size = "10 MB".into();
                self.ft_start_split(&f);
                e.next();
            }
            19 if self.ft_idle() => {
                let files: Vec<_> = fs::read_dir(e.dir.join("split_size"))
                    .map(|r| r.flatten().collect())
                    .unwrap_or_default();
                let max = files
                    .iter()
                    .filter_map(|f| f.metadata().ok())
                    .map(|m| m.len())
                    .max()
                    .unwrap_or(0);
                e.check(
                    files.len() >= 4 && max <= 10 << 20,
                    format!("split by 10 MB: {} parts, largest {max}", files.len()),
                );
                self.dialog = None;
                // Separator.
                fs::write(e.dir.join("sep.txt"), "## a\n1\n2\n## b\n3\n## c\n4\n5\n").unwrap();
                let mut f = SplitForm::new(Some(e.dir.join("sep.txt")));
                f.out_dir = e.dir.join("split_sep").to_string_lossy().into_owned();
                f.kind = SplitKind::Separator;
                f.sep = "^## ".into();
                f.sep_regex = true;
                self.ft_start_split(&f);
                e.next();
            }
            20 if self.ft_idle() => {
                let p3 = fs::read_to_string(e.dir.join("split_sep").join("sep_003.txt"))
                    .unwrap_or_default();
                e.check(
                    p3 == "## c\n4\n5\n",
                    format!("separator split part 3: {p3:?}"),
                );
                self.dialog = None;
                e.next();
            }
            // ---- F: checksums ---------------------------------------------
            21 => {
                self.ft_open_panel("checksum");
                self.ft_start_checksum(
                    HashSource::File,
                    &e.mid.to_string_lossy(),
                    Algo::ALL.to_vec(),
                );
                e.next();
            }
            22 if self.ft_idle() => {
                let res = match &self.ft.panel {
                    Some(Panel::Checksum(f)) => f.results.clone(),
                    _ => Vec::new(),
                };
                e.check(
                    res.len() == 4,
                    format!("4 checksums of the file ({})", res.len()),
                );
                let mut txt = String::new();
                for (a, h) in &res {
                    txt += &format!("{} {}\n", a.name(), h);
                }
                let _ = fs::write(e.dir.join("checksums.txt"), txt);
                // Document source.
                self.new_tab();
                let t = &mut self.tabs[self.active];
                let _ = t.doc.insert(0, "abc");
                self.ft_start_checksum(HashSource::Document, "", vec![Algo::Md5, Algo::Crc32]);
                e.next();
            }
            23 if self.ft_idle() => {
                let res = match &self.ft.panel {
                    Some(Panel::Checksum(f)) => f.results.clone(),
                    _ => Vec::new(),
                };
                let md5 = res
                    .iter()
                    .find(|(a, _)| *a == Algo::Md5)
                    .map(|(_, h)| h.as_str());
                let crc = res
                    .iter()
                    .find(|(a, _)| *a == Algo::Crc32)
                    .map(|(_, h)| h.as_str());
                e.check(
                    md5 == Some("900150983cd24fb0d6963f7d28e17f72") && crc == Some("352441c2"),
                    format!("document checksums of \"abc\": {res:?}"),
                );
                // Selection source.
                let t = &mut self.tabs[self.active];
                let _ = t.doc.insert(3, "def");
                t.ed.select(&mut t.doc, 1..3);
                self.ft_start_checksum(HashSource::Selection, "", vec![Algo::Crc32]);
                e.next();
            }
            24 if self.ft_idle() => {
                let res = match &self.ft.panel {
                    Some(Panel::Checksum(f)) => f.results.clone(),
                    _ => Vec::new(),
                };
                let want = myedit_filetools::hash::hash_bytes(b"bc", &[Algo::Crc32]);
                e.check(
                    res == want,
                    format!("selection checksum of \"bc\": {res:?}"),
                );
                self.ft.panel = None;
                e.next();
            }
            // ---- G: verify after save ---------------------------------------
            25 => {
                self.settings.verify_after_save = true;
                self.message = None;
                let idx = self.active;
                let target = e.dir.join("verify.txt");
                let ok = self.start_save(idx, target, SaveOptions::default(), false);
                e.check(ok, "saved a new file with verification on");
                e.next();
            }
            26 => {
                let done = self
                    .message
                    .as_ref()
                    .is_some_and(|(m, _)| m.contains("Verificado"));
                if done {
                    e.check(
                        true,
                        format!(
                            "verification passed: {:?}",
                            self.message.as_ref().map(|m| m.0.clone())
                        ),
                    );
                    // A document that differs from the file on disk fails.
                    let t = &mut self.tabs[self.active];
                    let _ = t.doc.insert(0, "Z");
                    let (enc, bom) = (t.doc.encoding(), t.doc.has_bom());
                    let snap = t.doc.snapshot();
                    let path = e.dir.join("verify.txt");
                    self.errors.clear();
                    self.ft.verifies.push(spawn("Verificando", move |p| {
                        Out::Verified(
                            "verify.txt".into(),
                            myedit_filetools::hash::verify_saved(&snap, &path, enc, bom, p),
                        )
                    }));
                    e.next();
                } else if e.step_timeout(30) {
                    e.check(
                        false,
                        format!("verification message never appeared ({:?})", self.message),
                    );
                    e.next();
                }
            }
            27 => {
                if self
                    .errors
                    .iter()
                    .any(|m| m.contains("verificación") && m.contains("ha fallado"))
                {
                    e.check(true, "a modified file fails verification");
                    self.errors.clear();
                    e.next();
                } else if e.step_timeout(30) {
                    e.check(false, format!("mismatch not reported ({:?})", self.errors));
                    e.next();
                }
            }
            // ---- H: statistics ------------------------------------------------
            28 => {
                self.settings.verify_after_save = false;
                self.new_tab();
                let t = &mut self.tabs[self.active];
                let _ = t
                    .doc
                    .insert(0, "Hola mundo, esto es una prueba.\nSegunda línea\n");
                t.ed.select(&mut t.doc, 0..32);
                self.ft_open_panel("stats");
                e.next();
            }
            29 if self.ft_idle() => {
                let (d, s) = match &self.ft.panel {
                    Some(Panel::Stats(f)) => (f.doc, f.selection),
                    _ => (None, None),
                };
                e.check(
                    d.is_some_and(|d| d.words == 8 && d.lines == 2 && d.chars == 46),
                    format!("document statistics {d:?}"),
                );
                e.check(
                    s.is_some_and(|s| s.words == 6 && s.lines == 1),
                    format!("selection statistics {s:?}"),
                );
                self.ft.panel = None;
                e.next();
            }
            // ---- I: spell checker -----------------------------------------------
            30 => {
                self.new_tab();
                let t = &mut self.tabs[self.active];
                let _ = t.doc.insert(
                    0,
                    "Esto es una prueba con una palabr mal escrita y qwxzyk aparte.\n",
                );
                t.ed.set_caret(&mut t.doc, 0, false);
                self.settings.spell_enabled = true;
                self.settings.spell_lang = "es_ES".into();
                e.next();
            }
            31 => {
                let words: Vec<String> = {
                    let t = &self.tabs[self.active];
                    self.ft
                        .squiggles
                        .iter()
                        .map(|r| t.doc.text(r.clone()).into_owned())
                        .collect()
                };
                if words == ["palabr", "qwxzyk"] {
                    e.check(
                        true,
                        format!(
                            "underlined misspellings: {words:?} (after {} ms)",
                            e.at.elapsed().as_millis()
                        ),
                    );
                    let path = e.dir.join("spell.bmp");
                    ctx.request_screenshot(move |img| save_bmp(path, &img));
                    e.next();
                } else if e.step_timeout(90) {
                    e.check(
                        false,
                        format!("expected squiggles palabr+qwxzyk, got {words:?}"),
                    );
                    e.next();
                }
            }
            32 if e.waited(500) => {
                // Right-click popup on "palabr".
                let off = self.ft_e2e_text().find("palabr").unwrap_or(0) as u64 + 2;
                self.ft_open_popup(off, Pos2::new(200.0, 200.0));
                let sugg = self
                    .ft
                    .popup
                    .as_ref()
                    .map(|p| p.suggestions.clone())
                    .unwrap_or_default();
                e.check(
                    sugg.iter().any(|s| s == "palabra"),
                    format!("suggestions for palabr: {sugg:?}"),
                );
                self.ft_popup_action(PopupAct::Replace("palabra".into()));
                let text = self.ft_e2e_text();
                e.check(text.contains("una palabra mal"), "suggestion applied");
                e.next();
            }
            33 if e.waited(300) => {
                // Add qwxzyk to the personal dictionary.
                let text = self.ft_e2e_text();
                let off = text.find("qwxzyk").unwrap_or(0) as u64 + 1;
                // Make the cache catch up first.
                if self.ft.squiggles.iter().any(|r| {
                    let t = &self.tabs[self.active];
                    t.doc.text(r.clone()) == "qwxzyk"
                }) {
                    self.ft_open_popup(off, Pos2::new(200.0, 200.0));
                    e.check(
                        self.ft.popup.is_some(),
                        "popup opens on the misspelled word",
                    );
                    self.ft_popup_action(PopupAct::Add);
                    e.next();
                } else if e.step_timeout(20) {
                    e.check(false, "qwxzyk not underlined after the edit");
                    e.next();
                }
            }
            34 if e.waited(500) => {
                let t = &self.tabs[self.active];
                let left: Vec<String> = self
                    .ft
                    .squiggles
                    .iter()
                    .map(|r| t.doc.text(r.clone()).into_owned())
                    .collect();
                e.check(
                    left.is_empty(),
                    format!("personal dictionary word no longer underlined: {left:?}"),
                );
                let uw = settings::config_dir()
                    .map(|d| d.join("dictionaries").join("es_ES.user.txt"))
                    .and_then(|p| fs::read_to_string(p).ok())
                    .unwrap_or_default();
                e.check(
                    uw.trim() == "qwxzyk",
                    format!("personal dictionary file: {uw:?}"),
                );
                // Per-document language: switching to English underlines Spanish words.
                self.ft_set_language("en_US");
                e.next();
            }
            35 => {
                let t = &self.tabs[self.active];
                let words: Vec<String> = self
                    .ft
                    .squiggles
                    .iter()
                    .map(|r| t.doc.text(r.clone()).into_owned())
                    .collect();
                if words.iter().any(|w| w == "prueba") {
                    e.check(true, format!("language switched to en_US: {words:?}"));
                    // Per-document: another tab keeps the default (already en_US by setting).
                    let id = self.tabs[self.active].id;
                    e.check(
                        self.ft_lang_of(id) == "en_US",
                        "document language remembered",
                    );
                    e.next();
                } else if e.step_timeout(90) {
                    e.check(
                        false,
                        format!("english check did not underline Spanish words: {words:?}"),
                    );
                    e.next();
                }
            }
            36 => {
                self.settings.spell_enabled = false;
                self.finish(ctx, e);
            }
            _ => {
                if e.step < 1000 && e.step_timeout(240) {
                    e.check(false, format!("step {} timed out", e.step));
                    self.finish(ctx, e);
                }
            }
        }
    }
}
