//! Range write-back through the whole app (tests only): closing and
//! exiting wait for it, and range tabs survive a hot exit as ranges.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use eframe::egui::Context;
use myedit_core::LoadState;

use super::*;
use crate::instance::{Endpoint, Launch};
use crate::session::{self, SessionFile};

struct T {
    app: MyEditApp,
    ctx: Context,
}

/// Removes the test folder at the end of a test.
struct Base(PathBuf);

impl Drop for Base {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "myedit-ftt-{name}-{}-{}",
        std::process::id(),
        crate::insert::uuid_v4()
    ));
    fs::create_dir_all(root.join("session")).unwrap();
    fs::create_dir_all(root.join("files")).unwrap();
    root
}

fn start(root: &Path) -> T {
    session::set_test_root(root);
    let ctx = Context::default();
    let ep = Endpoint::named(&format!("ut-{}", crate::insert::uuid_v4()));
    let app = MyEditApp::new(&ctx, Launch::default(), ep);
    T { app, ctx }
}

fn wait<F: FnMut(&mut T) -> bool>(t: &mut T, mut done: F) {
    for _ in 0..4000 {
        if done(t) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out");
}

fn loaded(t: &mut T) -> bool {
    let mut ok = true;
    for tab in &mut t.app.tabs {
        tab.doc.poll();
        ok &= !tab.doc.is_saving()
            && matches!(
                tab.doc.load_state(),
                LoadState::Ready | LoadState::Failed(_)
            );
    }
    ok
}

/// Opens bytes `start..end` of `path` as an editable range tab.
fn open_range(t: &mut T, path: &Path, start: u64, end: u64) -> usize {
    let mut f = OpenRangeForm::new(Some(path.to_path_buf()));
    f.start = start.to_string();
    f.end = end.to_string();
    f.by_length = false;
    f.read_only = false;
    t.app.ft_start_range(&f);
    wait(t, |t| {
        t.app.ft_poll(&t.ctx.clone());
        t.app.ft.job.is_none()
    });
    assert!(t.app.errors.is_empty(), "{:?}", t.app.errors);
    wait(t, loaded);
    let i = t.app.active;
    assert!(t.app.tabs[i].range.is_some());
    i
}

fn replace_all(t: &mut T, i: usize, text: &str) {
    let d = &mut t.app.tabs[i].doc;
    let n = d.byte_len();
    d.delete(0..n).unwrap();
    d.insert(0, text).unwrap();
}

/// Polls the documents until tab `id`'s save has finished (the write-back
/// it triggers is left running).
fn finish_save(t: &mut T, id: u64) {
    wait(t, |t| {
        t.app.poll_documents(&t.ctx.clone(), 0.0);
        t.app
            .tab_index(id)
            .is_none_or(|i| !t.app.tabs[i].doc.is_saving())
    });
}

/// "Guardar" in the quit prompt of a range tab: the window closes only
/// after the write-back into the original finished; the tab stays open
/// until then (H1).
#[test]
fn quit_with_save_waits_for_the_range_write_back() {
    let r = root("quit");
    let _base = Base(r.clone());
    let orig = r.join("files").join("big.txt");
    fs::write(&orig, "0123456789".repeat(1000)).unwrap();
    let mut t = start(&r);
    let i = open_range(&mut t, &orig, 10, 20);
    let id = t.app.tabs[i].id;
    replace_all(&mut t, i, "ABCDEFGHIJ");
    t.app.exiting = true;
    t.app.save_tab(i, true);
    finish_save(&mut t, id);
    // The write-back runs now: closing must wait (and say so).
    assert!(t.app.ft.job.as_ref().is_some_and(|j| j.write));
    t.app.handle_close_request(&t.ctx.clone());
    assert!(
        !t.app.allow_close,
        "closed while the range was being written"
    );
    assert!(t
        .app
        .message
        .as_ref()
        .is_some_and(|m| m.0.contains("Esperando")));
    assert!(
        t.app.tab_index(id).is_some(),
        "tab closed before its write-back"
    );
    wait(&mut t, |t| {
        t.app.ft_poll(&t.ctx.clone());
        t.app.ft.job.is_none()
    });
    assert!(t.app.tab_index(id).is_none(), "closed once written back");
    t.app.handle_close_request(&t.ctx.clone());
    assert!(t.app.allow_close);
    let s = fs::read_to_string(&orig).unwrap();
    assert_eq!(&s[..30], "0123456789ABCDEFGHIJ0123456789");
}

/// A failed write-back stops the quit and keeps the tab (unsaved).
#[test]
fn failed_write_back_cancels_the_quit_and_keeps_the_tab() {
    let r = root("fail");
    let _base = Base(r.clone());
    let orig = r.join("files").join("big.txt");
    fs::write(&orig, "0123456789".repeat(100)).unwrap();
    let mut t = start(&r);
    let i = open_range(&mut t, &orig, 0, 10);
    let id = t.app.tabs[i].id;
    replace_all(&mut t, i, "abcdefghij");
    // Changed by another program: the write-back refuses.
    std::thread::sleep(Duration::from_millis(20));
    fs::write(&orig, "x".repeat(1001)).unwrap();
    t.app.exiting = true;
    t.app.save_tab(i, true);
    finish_save(&mut t, id);
    wait(&mut t, |t| {
        t.app.ft_poll(&t.ctx.clone());
        t.app.ft.job.is_none()
    });
    assert!(!t.app.exiting, "quit must stop");
    let i = t.app.tab_index(id).expect("tab kept");
    assert!(t.app.tabs[i].has_unsaved());
    assert!(!t.app.errors.is_empty());
    assert_eq!(fs::read_to_string(&orig).unwrap(), "x".repeat(1001));
}

/// The window going away without the close flow blocks until a running
/// write-back has finished (H1, `ft_on_exit`).
#[test]
fn exit_blocks_on_a_running_write_back() {
    let r = root("exit");
    let _base = Base(r.clone());
    let orig = r.join("files").join("big.txt");
    fs::write(&orig, "0123456789".repeat(1000)).unwrap();
    let mut t = start(&r);
    let i = open_range(&mut t, &orig, 0, 10);
    let id = t.app.tabs[i].id;
    replace_all(&mut t, i, "ZZZZZZZZZZ");
    t.app.save_tab(i, false);
    finish_save(&mut t, id);
    assert!(t.app.ft.job.as_ref().is_some_and(|j| j.write));
    t.app.ft_on_exit();
    assert!(t.app.ft.job.is_none());
    assert!(fs::read_to_string(&orig)
        .unwrap()
        .starts_with("ZZZZZZZZZZ0123"));
}

/// Hot exit keeps a range tab as a range of its original (origin, offset,
/// length, editable), and a changed original is reported on restore with
/// the write-back target kept (it then refuses to overwrite it) (M6).
#[test]
fn range_tabs_survive_hot_exit_as_ranges() {
    let r = root("session");
    let _base = Base(r.clone());
    let orig = r.join("files").join("big.txt");
    fs::write(&orig, "0123456789".repeat(1000)).unwrap();
    let mut t = start(&r);
    t.app.settings.workspace.hot_exit = true;
    let i = open_range(&mut t, &orig, 100, 130);
    t.app.tabs[i].doc.insert(0, "NUEVO ").unwrap();
    assert!(t.app.ws_exit_save().is_empty());
    let s = SessionFile::load(&r.join("session")).unwrap();
    let st = s
        .tabs
        .iter()
        .find_map(|x| x.range.clone())
        .expect("range kept in the session");
    assert_eq!(
        (st.origin.as_path(), st.start, st.end),
        (orig.as_path(), 100, 130)
    );
    assert!(st.editable);
    t.app.ft_on_exit();
    let temp = t.app.tabs[i].range.as_ref().unwrap().temp.clone();
    assert!(temp.is_file(), "working copy kept for the session");
    t.app.tabs.clear();
    drop(t);
    // Restart (on a copy of the session): the tab is a range again.
    let restart = |n: &str| {
        let r2 = r.join(n);
        copy_dir(&r.join("session"), &r2.join("session"));
        let mut t = start(&r2);
        wait(&mut t, loaded);
        t
    };
    let mut t2 = restart("again");
    let j = t2
        .app
        .tabs
        .iter()
        .position(|x| x.range.is_some())
        .expect("range tab restored");
    let info = t2.app.tabs[j].range.as_ref().unwrap();
    assert_eq!(
        (info.origin.clone(), info.range.clone()),
        (orig.clone(), 100..130)
    );
    assert!(!info.read_only);
    assert!(t2.app.tabs[j].has_unsaved());
    assert!(t2.app.errors.is_empty(), "{:?}", t2.app.errors);
    t2.app.tabs.clear();
    drop(t2);
    // The original changed meanwhile: warned, target kept, never written.
    std::thread::sleep(Duration::from_millis(20));
    fs::write(&orig, "cambiado fuera").unwrap();
    let mut t3 = restart("changed");
    let j = t3
        .app
        .tabs
        .iter()
        .position(|x| x.range.is_some())
        .expect("target never dropped");
    assert!(
        t3.app.errors.iter().any(|e| e.contains("ha cambiado")),
        "{:?}",
        t3.app.errors
    );
    let st = t3.app.tabs[j].range.as_ref().unwrap().stamp;
    t3.app.tabs.clear();
    assert!(myedit_filetools::range::write_back(
        &orig,
        100..130,
        &st,
        &temp,
        &myedit_filetools::Progress::new()
    )
    .is_err());
    assert_eq!(fs::read_to_string(&orig).unwrap(), "cambiado fuera");
    // The restored tab is closed: the previous run's temp folder
    // (myedit-ranges-<pid>-<id>) is removed at exit.
    let old_root = temp.parent().unwrap().parent().unwrap().to_path_buf();
    assert!(old_root
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("myedit-ranges-"));
    t3.app.ft_on_exit();
    assert!(!old_root.exists(), "{} left behind", old_root.display());
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap().flatten() {
        let p = e.path();
        if p.is_file() {
            fs::copy(&p, to.join(e.file_name())).unwrap();
        }
    }
}

/// A normal open of a file with the journal of an interrupted range
/// write-back asks first; restoring puts back the old bytes only while the
/// region is as that write left it, and a stale journal (the region edited
/// afterwards) is discarded with a warning instead of overwriting the edit.
#[test]
fn normal_open_warns_about_a_leftover_journal() {
    use myedit_filetools::range::{journal_path, write_journal};
    let base = Base(root("journal"));
    let mut t = start(&base.0);
    let f = base.0.join("files").join("big.txt");
    let old: Vec<u8> = (0..3000u32).map(|i| b'a' + (i % 26) as u8).collect();
    let new: Vec<u8> = (0..2000u32).map(|i| b'A' + (i % 26) as u8).collect();
    let nd = base.0.join("new.bin");
    fs::write(&nd, &new).unwrap();
    let crash = |torn_edit: Option<&[u8]>| {
        fs::write(&f, &old).unwrap();
        write_journal(&f, 500..2500, 3000, &mut fs::File::open(&nd).unwrap()).unwrap();
        // Crash: the first blocks written, the rest still old.
        let mut torn = old.clone();
        torn[500..1024].copy_from_slice(&new[..524]);
        if let Some(e) = torn_edit {
            torn[2000..2000 + e.len()].copy_from_slice(e);
        }
        fs::write(&f, &torn).unwrap();
        torn
    };
    // Torn region: asked, restored, opened.
    crash(None);
    assert!(!t.app.open_path_with(f.clone(), None));
    assert!(t.app.tabs.iter().all(|t| t.doc.path().is_none()));
    let Some(Dialog::Journal { path, .. }) = t.app.dialog.take() else {
        panic!("no journal dialog")
    };
    t.app.ft_journal_answer(path, None, None, true);
    assert_eq!(fs::read(&f).unwrap(), old);
    assert!(!journal_path(&f).exists());
    assert!(t.app.tabs.iter().any(|t| t.doc.path().is_some()));
    t.app.tabs.clear();
    t.app.new_tab();
    t.app.active = 0;
    // Stale journal: the region was edited after the crash. Nothing is
    // overwritten; the user is warned.
    let later = crash(Some(b"LATER EDIT"));
    assert!(!t.app.open_path_with(f.clone(), None));
    let Some(Dialog::Journal { path, .. }) = t.app.dialog.take() else {
        panic!("no journal dialog")
    };
    t.app.ft_journal_answer(path, None, None, true);
    assert_eq!(fs::read(&f).unwrap(), later);
    assert!(!journal_path(&f).exists());
    assert!(
        matches!(&t.app.dialog, Some(Dialog::Notice(w)) if w.contains("descartado")),
        "warning shown"
    );
    t.app.dialog = None;
    t.app.tabs.clear();
    t.app.new_tab();
    t.app.active = 0;
    // "Abrir sin restaurar" keeps the journal (asked again next time).
    crash(None);
    assert!(!t.app.open_path_with(f.clone(), None));
    let Some(Dialog::Journal { path, .. }) = t.app.dialog.take() else {
        panic!("no journal dialog")
    };
    t.app.ft_journal_answer(path, None, None, false);
    assert!(journal_path(&f).exists());
    t.app.tabs.clear();
}

/// "Guardar todo" with two ranges of one file: one write-back at a time
/// (the second waits in a queue, so it never touches the first one's live
/// journal), the second follows the first's change of length, and the
/// file cannot be opened or its journal restored meanwhile.
#[test]
fn write_backs_into_one_file_run_one_at_a_time() {
    let r = root("queue");
    let _base = Base(r.clone());
    let orig = r.join("files").join("big.txt");
    let base: String = "0123456789".repeat(100);
    fs::write(&orig, &base).unwrap();
    let mut t = start(&r);
    let a = open_range(&mut t, &orig, 0, 10);
    // The same file through another spelling of its path: still one queue
    // (the paths are compared by the file they name).
    let other = r.join("files").join(".").join("big.txt");
    let b = open_range(&mut t, &other, 50, 60);
    let (ida, idb) = (t.app.tabs[a].id, t.app.tabs[b].id);
    replace_all(&mut t, a, "ABCDEFGHIJKL"); // 2 bytes longer
    replace_all(&mut t, b, "abcdefghij");
    // Both working copies saved, then the write-backs asked together.
    t.app.save_tab(a, false);
    t.app.save_tab(b, false);
    wait(&mut t, |t| {
        t.app.tabs.iter_mut().all(|x| {
            x.doc.poll();
            !x.doc.is_saving()
        })
    });
    t.app.ft_saved(vec![ida, idb]);
    assert_eq!(t.app.ft.write_queue, vec![idb], "second one queued");
    let writes = t
        .app
        .ft
        .job
        .iter()
        .chain(&t.app.ft.verifies)
        .filter(|j| j.write)
        .count();
    assert_eq!(writes, 1, "one write-back at a time");
    // Meanwhile the file is neither opened nor its journal restored.
    assert!(!t.app.open_path_with(orig.clone(), None));
    assert!(t.app.dialog.is_none());
    assert!(t.app.errors.iter().any(|e| e.contains("Se está guardando")));
    t.app.ft_journal_answer(orig.clone(), None, None, true);
    assert!(t
        .app
        .tabs
        .iter()
        .all(|x| x.doc.path() != Some(orig.as_path())));
    // Nor is a range of it opened (opening plays the journal back): the
    // range and advanced forms are refused, and they show as busy while
    // the write-back runs or is still being verified.
    let tabs = t.app.tabs.len();
    t.app.errors.clear();
    let mut f = OpenRangeForm::new(Some(other.clone()));
    f.start = "0".into();
    f.end = "5".into();
    f.by_length = false;
    t.app.ft_start_range(&f);
    t.app.ft_start_advanced(&AdvancedForm {
        path: orig.display().to_string(),
        width: "10".into(),
        macro_path: String::new(),
    });
    assert_eq!(t.app.errors.len(), 2, "{:?}", t.app.errors);
    assert!(t.app.errors.iter().all(|e| e.contains("Se está guardando")));
    assert!(t.app.ft.job.as_ref().is_none_or(|j| j.write));
    assert!(t.app.ft_env().busy);
    assert!(not_busy(&t.app).is_err());
    // Still busy once the write-back moves on to being verified.
    if let Some(job) = t.app.ft.job.take() {
        t.app.ft.verifies.push(job);
        assert!(t.app.ft_env().busy);
        assert!(not_busy(&t.app).is_err());
        t.app.ft.job = t.app.ft.verifies.pop();
    }
    assert_eq!(t.app.tabs.len(), tabs);
    t.app.errors.clear();
    wait(&mut t, |t| {
        t.app.ft_poll(&t.ctx.clone());
        t.app.ft.job.is_none() && t.app.ft.write_queue.is_empty() && t.app.ft.verifies.is_empty()
    });
    assert!(t.app.errors.is_empty(), "{:?}", t.app.errors);
    let want = format!("ABCDEFGHIJKL{}abcdefghij{}", &base[10..50], &base[60..]);
    assert_eq!(fs::read_to_string(&orig).unwrap(), want);
    let rb = t.app.tabs[t.app.tab_index(idb).unwrap()]
        .range
        .as_ref()
        .unwrap();
    assert_eq!(rb.range, 52..62, "moved by the first write-back");
    t.app.tabs.clear();
}

/// Restoring the session opens a file that has a leftover journal without
/// asking (its hot-exit changes are applied, nothing is set aside) and
/// warns about the journal instead.
#[test]
fn session_restore_opens_a_file_with_a_journal_and_warns() {
    use myedit_filetools::range::{journal_path, write_journal};
    let r = root("restore-journal");
    let _base = Base(r.clone());
    let f = r.join("files").join("doc.txt");
    fs::write(&f, "uno\ndos\ntres\n").unwrap();
    let mut t = start(&r);
    t.app.settings.workspace.hot_exit = true;
    assert!(t.app.open_path_with(f.clone(), None));
    wait(&mut t, loaded);
    let i = t.app.active;
    t.app.tabs[i].doc.insert(0, "CAMBIO ").unwrap();
    assert!(t.app.ws_exit_save().is_empty());
    t.app.tabs.clear();
    drop(t);
    // A crash during a range write-back left a journal.
    let nd = r.join("new.bin");
    fs::write(&nd, "UNO").unwrap();
    write_journal(&f, 0..3, 14, &mut fs::File::open(&nd).unwrap()).unwrap();
    let mut t = start(&r);
    wait(&mut t, loaded);
    assert!(t.app.dialog.is_none(), "no question while restoring");
    let i = t
        .app
        .tabs
        .iter()
        .position(|x| x.doc.path() == Some(f.as_path()))
        .expect("tab restored");
    assert!(t.app.tabs[i].has_unsaved(), "hot-exit changes applied");
    assert!(
        t.app.errors.iter().any(|e| e.contains("diario")),
        "{:?}",
        t.app.errors
    );
    assert!(journal_path(&f).exists(), "journal left for the user");
    assert!(!t.app.ft.restoring);
    t.app.tabs.clear();
}

/// Range temp folders of crashed runs are swept: only old ones, of a
/// process that no longer runs, never one in use.
#[test]
fn stale_range_temp_folders_are_swept() {
    use std::time::Duration;
    let r = root("sweep");
    let _base = Base(r.clone());
    let dead = 4_000_000_000u32; // no such process
    let mk = |name: &str| {
        let d = r.join(name);
        fs::create_dir_all(d.join("1")).unwrap();
        fs::write(d.join("1").join("x.txt"), "x").unwrap();
        d
    };
    let stale = mk(&format!("myedit-ranges-{dead}-abcd1234"));
    let stale_old_name = mk(&format!("myedit-ranges-{dead}"));
    let live = mk(&format!("myedit-ranges-{}-ffff0000", std::process::id()));
    let kept = mk(&format!("myedit-ranges-{dead}-kept0000"));
    let other = mk("myedit-otra-cosa");
    // Too recent for a week-long limit: nothing goes.
    let week = Duration::from_secs(7 * 24 * 3600);
    assert_eq!(sweep_stale_range_dirs(&r, &[], week), 0);
    assert!(stale.exists());
    // Old enough (limit 0 here).
    let keep = [kept.join("1").join("x.txt")];
    assert_eq!(sweep_stale_range_dirs(&r, &keep, Duration::ZERO), 2);
    assert!(!stale.exists() && !stale_old_name.exists());
    assert!(live.exists(), "a running process's folder stays");
    assert!(kept.exists(), "a folder in use stays");
    assert!(other.exists(), "other folders are not touched");
}

/// "Abrir avanzado" with a document macro (0.8.0): the macro is queued for
/// the tab it opened, both for the fixed-width view and a plain open; a
/// macro file that does not exist is an error and opens nothing.
#[test]
fn open_advanced_runs_a_macro_on_the_document() {
    let dir = root("advmacro");
    let file = dir.join("datos.txt");
    fs::write(&file, "x".repeat(300)).unwrap();
    let mac = dir.join("doc.jsee");
    fs::write(&mac, "document.selection.SelectAll();\n").unwrap();
    let mut t = start(&dir);
    let form = |width: &str, m: &Path| AdvancedForm {
        path: file.display().to_string(),
        width: width.into(),
        macro_path: m.display().to_string(),
    };
    // Plain open.
    t.app.ft_start_advanced(&form("", &mac));
    let id = t.app.tabs[t.app.active].id;
    assert_eq!(t.app.queued_macros(), [(mac.clone(), Some(id))]);
    wait(&mut t, loaded);
    // Fixed width: queued once the view is open.
    t.app.ft_start_advanced(&form("100", &mac));
    wait(&mut t, |t| {
        t.app.ft_poll(&t.ctx.clone());
        t.app.queued_macros().len() == 2
    });
    let id2 = t.app.tabs[t.app.active].id;
    assert_ne!(id, id2);
    assert!(t.app.tabs[t.app.active].range.is_some());
    assert_eq!(t.app.queued_macros()[1], (mac.clone(), Some(id2)));
    wait(&mut t, loaded);
    // A missing macro: an error, nothing opened or queued.
    let tabs = t.app.tabs.len();
    t.app.errors.clear();
    t.app.ft_start_advanced(&form("", &dir.join("no.jsee")));
    assert_eq!(t.app.tabs.len(), tabs);
    assert_eq!(t.app.queued_macros().len(), 2);
    assert!(!t.app.errors.is_empty() || t.app.dialog.is_some());
}

/// File-type configurations (0.8.0): a matching tab gets the type's tab
/// settings and wrap, its language when it opens, its encoding for a file
/// without BOM, and line ending / encoding for an empty file.
#[test]
fn file_types_apply_to_tabs() {
    use crate::filetypes::FileType;
    let dir = root("ftypes");
    let empty = dir.join("files").join("vacio.md");
    fs::write(&empty, b"").unwrap();
    let latin = dir.join("files").join("latin.md");
    fs::write(&latin, b"caf\xe9\r\n").unwrap();
    let other = dir.join("files").join("otro.txt");
    fs::write(&other, b"x\n").unwrap();
    let mut t = start(&dir);
    t.app.settings.file_types = vec![FileType {
        name: "Markdown".into(),
        extensions: "md markdown".into(),
        tab_width: Some(2),
        insert_spaces: Some(true),
        wrap: Some(true),
        syntax: Some("markdown".into()),
        encoding: Some("Windows-1252".into()),
        eol: Some("lf".into()),
    }];
    t.app.settings.word_wrap = false;
    for p in [&empty, &latin, &other] {
        t.app.open_path(p.clone());
    }
    wait(&mut t, loaded);
    t.app.sync_file_types();
    let at = |t: &T, p: &Path| {
        t.app
            .tabs
            .iter()
            .position(|x| x.doc.path().is_some_and(|q| q.file_name() == p.file_name()))
            .unwrap()
    };
    let (e, l, o) = (at(&t, &empty), at(&t, &latin), at(&t, &other));
    assert_eq!(t.app.tabs[e].ws.language.as_deref(), Some("markdown"));
    assert_eq!(t.app.tabs[e].doc.line_ending(), myedit_core::LineEnding::Lf);
    assert_eq!(t.app.tabs[e].doc.encoding().name(), "Windows-1252");
    assert_eq!(t.app.tab_indent(e), (2, true));
    assert!(t.app.tab_wraps(e));
    // No BOM: opened with the type's encoding.
    assert_eq!(t.app.tabs[l].doc.encoding().name(), "Windows-1252");
    assert_eq!(t.app.tabs[l].doc.text(0..5), "café");
    // The line ending of a file with text is its own.
    assert_eq!(
        t.app.tabs[l].doc.line_ending(),
        myedit_core::LineEnding::CrLf
    );
    // Not a Markdown file: general settings.
    assert!(t.app.tab_file_type(o).is_none());
    assert!(!t.app.tab_wraps(o));
    assert_eq!(t.app.tabs[o].ws.language, None);
    // A language chosen by the user is not replaced when types change.
    t.app.tabs[l].ws.language = Some("plain".into());
    let types = t.app.settings.file_types.clone();
    t.app.set_file_types(&t.ctx.clone(), types);
    t.app.sync_file_types();
    assert_eq!(t.app.tabs[l].ws.language.as_deref(), Some("plain"));
}

/// Settings synchronisation from the app (0.8.0), temp folders only:
/// the first run sends both files, a change in the folder is received and
/// applied, and changes on both sides are a conflict until resolved.
#[test]
fn settings_sync_through_a_folder() {
    use crate::sync::Plan;
    use std::collections::BTreeMap;
    let dir = root("sync");
    let nas = dir.join("nas");
    fs::create_dir_all(&nas).unwrap();
    let mut t = start(&dir);
    assert!(
        t.app.sync_settings_run(&BTreeMap::new()).is_err(),
        "no folder"
    );
    t.app.settings.sync.folder = nas.display().to_string();
    t.app.settings.word_wrap = true;
    let o = t.app.sync_settings_run(&BTreeMap::new()).unwrap();
    assert!(o.pushed.contains(&"settings.json"), "{o:?}");
    let shared = fs::read_to_string(nas.join("settings.json")).unwrap();
    assert!(
        !shared.contains("\"sync\""),
        "machine-specific key left out"
    );
    // Another machine changes the shared copy: received and applied.
    let mut v: serde_json::Value = serde_json::from_str(&shared).unwrap();
    v["word_wrap"] = false.into();
    v["font_size"] = 21.0.into();
    fs::write(nas.join("settings.json"), serde_json::to_vec(&v).unwrap()).unwrap();
    let o = t.app.sync_settings_run(&BTreeMap::new()).unwrap();
    assert_eq!(o.pulled, ["settings.json"]);
    assert!(!t.app.settings.word_wrap);
    assert_eq!(t.app.settings.font_size, 21.0);
    assert_eq!(t.app.settings.sync.folder, nas.display().to_string());
    // Nothing changed: in sync.
    let o = t.app.sync_settings_run(&BTreeMap::new()).unwrap();
    assert!(o.pushed.is_empty() && o.pulled.is_empty() && o.conflicts.is_empty());
    // Both change: a conflict, nothing copied, then resolved.
    t.app.settings.minimap = !t.app.settings.minimap;
    v["theme"] = "Dark".into();
    fs::write(nas.join("settings.json"), serde_json::to_vec(&v).unwrap()).unwrap();
    let o = t.app.sync_settings_run(&BTreeMap::new()).unwrap();
    assert_eq!(o.conflicts.len(), 1);
    assert_eq!(o.conflicts[0].plan, Plan::Conflict);
    let mine = t.app.settings.minimap;
    let mut choose = BTreeMap::new();
    choose.insert("settings.json".to_string(), Plan::Push);
    let o = t.app.sync_settings_run(&choose).unwrap();
    assert_eq!(o.pushed, ["settings.json"]);
    let shared: serde_json::Value =
        serde_json::from_slice(&fs::read(nas.join("settings.json")).unwrap()).unwrap();
    assert_eq!(shared["minimap"], mine);
    // One invalid file refuses the whole synchronisation before anything
    // is copied: the good settings.json of the folder is not pulled either.
    let local = crate::settings::config_dir().unwrap();
    // (The run saves what is in memory first.)
    t.app.settings.save();
    let before = fs::read(local.join("settings.json")).unwrap();
    let presync = fs::read(local.join("settings.json.presync")).ok();
    let mut v = shared.clone();
    v["word_wrap"] = (!t.app.settings.word_wrap).into();
    fs::write(nas.join("settings.json"), serde_json::to_vec(&v).unwrap()).unwrap();
    fs::write(nas.join("keybindings.json"), b"{\"edit.undo\": [").unwrap();
    let wrap = t.app.settings.word_wrap;
    let e = t.app.sync_settings_run(&BTreeMap::new()).unwrap_err();
    assert!(e.contains("keybindings.json"), "{e}");
    assert_eq!(t.app.settings.word_wrap, wrap, "nothing applied");
    assert_eq!(fs::read(local.join("settings.json")).unwrap(), before);
    assert_eq!(fs::read(local.join("settings.json.presync")).ok(), presync);
}
