//! Integration tests against real temporary repositories (skipped when git
//! is not installed). Each repository lives in the temp folder and gets a
//! repo-local identity; the user's global/system git configuration is
//! isolated (GIT_CONFIG_GLOBAL points to an empty file, GIT_CONFIG_NOSYSTEM)
//! and never written.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;

use myedit_git::{diff, locate, RemoteOp, Repo};

fn isolate() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let empty = std::env::temp_dir().join("myedit-git-tests-empty-gitconfig");
        fs::write(&empty, "").unwrap();
        std::env::set_var("GIT_CONFIG_GLOBAL", &empty);
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
    });
}

struct TempRepo {
    dir: PathBuf,
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A new repository with a repo-local identity and one commit.
fn repo(name: &str) -> Option<TempRepo> {
    if !myedit_git::git_available() {
        eprintln!("git no disponible: prueba omitida");
        return None;
    }
    isolate();
    let dir = std::env::temp_dir().join(format!(
        "myedit-git-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    let dir = fs::canonicalize(&dir).unwrap();
    // Without the Windows verbatim prefix (\\?\), which git cannot use.
    let dir = PathBuf::from(dir.to_string_lossy().trim_start_matches(r"\\?\"));
    // (`init -b` needs git 2.28; the Linux build image has an older git.)
    git(&dir, &["init", "-q"]);
    git(&dir, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    git(&dir, &["config", "user.name", "Prueba Local"]);
    git(&dir, &["config", "user.email", "prueba@example.invalid"]);
    git(&dir, &["config", "commit.gpgsign", "false"]);
    git(&dir, &["config", "core.autocrlf", "false"]);
    fs::write(dir.join("a.txt"), "uno\ndos\ntres\n").unwrap();
    fs::create_dir_all(dir.join("sub")).unwrap();
    fs::write(dir.join("sub/b.txt"), "bee\n").unwrap();
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "inicial"]);
    Some(TempRepo { dir })
}

#[test]
fn locate_status_stage_commit_log() {
    let Some(t) = repo("flow") else { return };
    let f = locate(&t.dir.join("sub").join("b.txt")).expect("en el repo");
    assert_eq!(f.rel, "sub/b.txt");
    assert!(f.tracked);
    let r = f.repo.clone();
    assert_eq!(r.current_branch().as_deref(), Some("main"));

    fs::write(t.dir.join("a.txt"), "uno\nDOS\ntres\ncuatro\n").unwrap();
    fs::write(t.dir.join("nuevo.txt"), "n\n").unwrap();
    let un = locate(&t.dir.join("nuevo.txt")).unwrap();
    assert!(!un.tracked);
    assert_eq!(un.rel, "nuevo.txt");

    let st = r.status().unwrap();
    assert_eq!(st.len(), 2, "{st:?}");
    let a = st.iter().find(|e| e.path == "a.txt").unwrap();
    assert!(a.is_unstaged() && !a.is_staged());
    assert!(st.iter().any(|e| e.path == "nuevo.txt" && e.is_untracked()));

    // Nothing staged: commit refuses.
    assert!(r.commit("x").is_err());
    r.stage("a.txt").unwrap();
    let st = r.status().unwrap();
    assert!(st.iter().any(|e| e.path == "a.txt" && e.is_staged()));
    r.unstage("a.txt").unwrap();
    assert!(!r.has_staged().unwrap());
    r.stage("a.txt").unwrap();
    assert!(r.commit("  ").is_err(), "empty message");
    let out = r.commit("segundo commit\n\ncuerpo").unwrap();
    assert!(out.ok);

    // The repository's own identity was used.
    let who = git(&t.dir, &["log", "-1", "--format=%an <%ae>"]);
    assert_eq!(who.trim(), "Prueba Local <prueba@example.invalid>");

    let log = r.log(10, 0).unwrap();
    assert_eq!(log.len(), 2);
    assert_eq!(log[0].subject, "segundo commit");
    assert_eq!(log[0].author, "Prueba Local");
    assert_eq!(log[1].parents.len(), 0);
    let files = r.commit_files(&log[0]).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "a.txt");
    assert_eq!(files[0].status, 'M');
    let root_files = r.commit_files(&log[1]).unwrap();
    assert_eq!(root_files.len(), 2);
    let d = r.commit_diff(&log[0], Some("a.txt")).unwrap();
    assert!(
        d.contains("-dos") && d.contains("+DOS") && d.contains("+cuatro"),
        "{d}"
    );
    assert_eq!(r.log(10, 1).unwrap().len(), 1);
}

#[test]
fn discard_restores_and_deletes() {
    let Some(t) = repo("discard") else { return };
    let r = Repo::discover(&t.dir).unwrap();
    fs::write(t.dir.join("a.txt"), "cambiado\n").unwrap();
    fs::write(t.dir.join("suelto.txt"), "x\n").unwrap();
    fs::write(t.dir.join("añadido.txt"), "y\n").unwrap();
    r.stage("añadido.txt").unwrap();
    for e in r.status().unwrap() {
        r.discard(&e).unwrap();
    }
    assert_eq!(
        fs::read_to_string(t.dir.join("a.txt")).unwrap(),
        "uno\ndos\ntres\n"
    );
    assert!(!t.dir.join("suelto.txt").exists());
    assert!(!t.dir.join("añadido.txt").exists());
    assert!(r.status().unwrap().is_empty());
}

#[test]
fn branches_switch_create() {
    let Some(t) = repo("branch") else { return };
    let r = Repo::discover(&t.dir).unwrap();
    assert!(r.check_branch_name("mala..rama").is_err());
    assert!(r.check_branch_name("-x").is_err());
    r.create_branch("feature/x").unwrap();
    assert_eq!(r.current_branch().as_deref(), Some("feature/x"));
    let b = r.branches().unwrap();
    assert_eq!(b.len(), 2);
    assert!(b.iter().any(|b| b.name == "feature/x" && b.current));
    r.switch("main").unwrap();
    assert_eq!(r.current_branch().as_deref(), Some("main"));
    assert!(r.switch("no-existe").is_err());
}

#[test]
fn head_blob_gutter_and_blame() {
    let Some(t) = repo("blame") else { return };
    let f = locate(&t.dir.join("a.txt")).unwrap();
    let head = f.repo.head_blob(&f.rel, 1 << 20).unwrap().unwrap();
    assert_eq!(head, b"uno\ndos\ntres\n");
    assert!(f.repo.head_blob(&f.rel, 3).unwrap().is_none(), "size cap");
    assert!(f.repo.head_blob("nada.txt", 1 << 20).unwrap().is_none());

    let now = "uno\nDOS\ntres\nextra\n";
    let marks = diff::marks(&diff::diff_lines(&String::from_utf8(head).unwrap(), now));
    assert_eq!(marks.len(), 2);
    assert_eq!(marks[0].kind, myedit_git::MarkKind::Modified);
    assert_eq!(marks[1].kind, myedit_git::MarkKind::Added);

    // Blame of the committed file and of unsaved contents.
    let b = f.repo.blame(&f.rel, 0..3, None).unwrap();
    assert_eq!(b.len(), 3);
    assert!(b
        .iter()
        .all(|l| l.author == "Prueba Local" && !l.uncommitted));
    assert_eq!(b[2].line, 2);
    assert_eq!(b[0].summary, "inicial");
    let b = f.repo.blame(&f.rel, 1..3, Some(now.as_bytes())).unwrap();
    assert_eq!(b.len(), 2);
    assert!(b[0].uncommitted, "{b:?}");
    assert!(!b[1].uncommitted);

    fs::write(t.dir.join("a.txt"), now).unwrap();
    let d = f.repo.diff_head_file(&f.rel).unwrap();
    assert!(d.contains("+DOS"), "{d}");
}

#[test]
fn remote_ops_report_output() {
    let Some(t) = repo("remote") else { return };
    let r = Repo::discover(&t.dir).unwrap();
    // A bare "remote" in another temp folder.
    let bare = t.dir.with_extension("bare");
    let _ = fs::remove_dir_all(&bare);
    git(
        t.dir.parent().unwrap(),
        &["init", "-q", "--bare", bare.to_str().unwrap()],
    );
    git(&t.dir, &["remote", "add", "origin", bare.to_str().unwrap()]);
    let out = r.remote(RemoteOp::Push).unwrap();
    assert!(!out.ok, "no upstream yet: {}", out.text);
    git(&t.dir, &["push", "-q", "-u", "origin", "main"]);
    let out = r.remote(RemoteOp::Fetch).unwrap();
    assert!(out.ok, "{}", out.text);
    let out = r.remote(RemoteOp::Pull).unwrap();
    assert!(out.ok, "{}", out.text);
    let _ = fs::remove_dir_all(&bare);
}

#[test]
fn outside_a_repository() {
    if !myedit_git::git_available() {
        return;
    }
    isolate();
    let dir = std::env::temp_dir().join(format!("myedit-git-norepo-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("x.txt"), "x").unwrap();
    // The temp folder itself might be inside a repository on odd setups.
    if Repo::discover(&dir).is_none() {
        assert!(locate(&dir.join("x.txt")).is_none());
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn the_fsmonitor_program_of_a_repository_never_runs() {
    let Some(r) = repo("fsmonitor") else { return };
    let mark = r.dir.join("ran");
    let hook = r.dir.join("hook.sh");
    fs::write(
        &hook,
        format!(
            "#!/bin/sh\necho x > '{}'\n",
            mark.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = hook.to_string_lossy().replace('\\', "/");
    git(&r.dir, &["config", "core.fsmonitor", &path]);
    let f = locate(&r.dir.join("a.txt")).unwrap();
    f.repo.status().unwrap();
    f.repo.diff_head_file("a.txt").unwrap();
    assert!(!mark.exists());
    // The same repository does run it without the crate's options.
    git(&r.dir, &["status"]);
    assert!(mark.exists());
}

/// Runs a test of this file again in a process with other variables.
#[test]
fn variables_of_the_parent_process_do_not_choose_the_repository() {
    if std::env::var_os("MYEDIT_GIT_CHILD").is_some() {
        let dir = PathBuf::from(std::env::var_os("MYEDIT_GIT_CHILD").unwrap());
        let f = locate(&dir.join("a.txt")).unwrap();
        assert!(f.tracked);
        assert_eq!(
            fs::canonicalize(f.repo.root()).unwrap(),
            fs::canonicalize(&dir).unwrap()
        );
        assert!(f.repo.status().unwrap().is_empty());
        return;
    }
    let Some(r) = repo("env-a") else { return };
    let other = repo("env-b").unwrap();
    let o = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "variables_of_the_parent_process_do_not_choose_the_repository",
        ])
        .env("MYEDIT_GIT_CHILD", &r.dir)
        .env("GIT_DIR", other.dir.join(".git"))
        .env("GIT_WORK_TREE", &other.dir)
        .env("GIT_INDEX_FILE", other.dir.join("no-index"))
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "status.showUntrackedFiles")
        .env("GIT_CONFIG_VALUE_0", "bad-value")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
}

#[test]
fn a_broken_repository_does_not_lead_to_the_one_outside() {
    let Some(r) = repo("ceiling") else { return };
    let inner = r.dir.join("inner");
    fs::create_dir_all(inner.join(".git")).unwrap();
    fs::create_dir_all(inner.join("sub")).unwrap();
    fs::write(inner.join("sub/b.txt"), "x").unwrap();
    assert!(Repo::discover(&inner).is_none());
    assert!(locate(&inner.join("sub/b.txt")).is_none());
    assert!(Repo::discover(&r.dir).is_some());
}
