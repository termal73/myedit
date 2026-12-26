//! Folder trust: git and the language servers run programs that the opened
//! folder can choose (`core.fsmonitor`, `core.sshCommand` and `filter.*` of
//! its `.git/config`, `build.rs`...), so neither runs in a folder until the
//! user trusts it.
//!
//! The answers are kept by canonical path (symbolic links and junctions
//! resolved) in `trusted_folders.json`, apart from `settings.json`: they
//! belong to this computer and are never synchronised, exported or imported.
//! Trusting a folder covers its subfolders, except the repositories inside
//! it, which are asked about on their own. Folders with a bit of everything
//! (the user profile, Downloads, a whole drive...) never cover what is
//! inside them, and a repository or project there does not count.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "trusted_folders.json";

/// A folder the user is (or can be) asked about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    /// Canonical path.
    pub path: PathBuf,
    /// The answer covers the subfolders too (a repository or a project;
    /// false for a plain folder with loose files).
    #[serde(default)]
    pub subfolders: bool,
}

/// The user's answers.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Answers {
    pub trusted: Vec<Folder>,
    /// Folders answered "No confiar": not asked again.
    pub denied: Vec<PathBuf>,
}

#[derive(Default)]
struct Inner {
    file: Option<PathBuf>,
    answers: Answers,
    /// Modification time of `file` when it was read or written.
    read: Option<SystemTime>,
    generation: u64,
}

/// Shared handle to the answers (git asks from its worker threads). The
/// default one trusts nothing and is not saved.
#[derive(Clone, Default)]
pub struct Trust(Arc<Mutex<Inner>>);

/// Whether git would take `dir` for a repository: it has `.git` (folder or
/// file), or is itself a repository without a work tree.
fn is_repo(dir: &Path) -> bool {
    let has = |n: &str| dir.join(n).symlink_metadata().is_ok();
    has(".git")
        || (dir.file_name().is_some_and(|n| n != ".git")
            && has("HEAD")
            && (has("commondir") || (has("objects") && has("refs"))))
}

/// Whether canonical folder `dir` holds too many unrelated things to answer
/// for all of them: a drive root, the user profile, Downloads, Desktop,
/// Documents, OneDrive, the temporary folder, or anything above them.
fn is_broad(dir: &Path) -> bool {
    static PERSONAL: OnceLock<Vec<PathBuf>> = OnceLock::new();
    let personal = PERSONAL.get_or_init(|| {
        let mut v = vec![std::env::temp_dir()];
        #[cfg(windows)]
        v.extend(myedit_shell::folders::personal());
        for var in [
            "USERPROFILE",
            "HOME",
            "OneDrive",
            "OneDriveConsumer",
            "OneDriveCommercial",
        ] {
            let Some(d) = std::env::var_os(var).filter(|d| !d.is_empty()) else {
                continue;
            };
            let d = PathBuf::from(d);
            v.extend(["Downloads", "Desktop", "Documents", "OneDrive"].map(|n| d.join(n)));
            v.push(d);
        }
        v.iter().filter_map(|d| fs::canonicalize(d).ok()).collect()
    });
    dir.parent().is_none() || personal.iter().any(|p| p.starts_with(dir))
}

/// The nearest repository around canonical folder `dir`.
fn repo_of(dir: &Path) -> Option<&Path> {
    dir.ancestors()
        .take_while(|d| !is_broad(d))
        .find(|d| is_repo(d))
}

/// Folder where a program works on `file`, and whether it is a project (not
/// just the file's folder). A project file lying in a broad folder is
/// ignored.
pub fn workspace(file: &Path, markers: &[String]) -> (PathBuf, bool) {
    let root = myedit_lsp::config::find_root(file, markers);
    if !fs::canonicalize(&root).is_ok_and(|r| is_broad(&r)) {
        let project = markers.iter().any(|m| root.join(m).exists());
        return (root, project);
    }
    let dir = file.parent().unwrap_or(file);
    let canonical = fs::canonicalize(dir).unwrap_or_default();
    match repo_of(&canonical) {
        Some(r) => (PathBuf::from(shown(r)), false),
        None => (dir.to_path_buf(), false),
    }
}

impl Answers {
    /// Whether canonical folder `dir` is trusted.
    fn covers(&self, dir: &Path) -> bool {
        let repo = repo_of(dir);
        self.trusted.iter().any(|t| {
            if !t.subfolders {
                return dir == t.path && repo.is_none();
            }
            // A repository below the trusted folder is a separate one.
            !is_broad(&t.path)
                && dir.starts_with(&t.path)
                && repo.is_none_or(|r| r == t.path || !r.starts_with(&t.path))
        })
    }

    fn remove(&mut self, path: &Path) {
        self.trusted.retain(|t| t.path != path);
        self.denied.retain(|p| p != path);
    }
}

fn modified(file: &Path) -> Option<SystemTime> {
    fs::metadata(file).and_then(|m| m.modified()).ok()
}

fn load(file: &Path) -> Answers {
    fs::read(file)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

impl Trust {
    /// The answers saved in configuration folder `dir`.
    pub fn open(dir: Option<PathBuf>) -> Trust {
        let file = dir.map(|d| d.join(FILE_NAME));
        let read = file.as_deref().and_then(modified);
        let answers = file.as_deref().map(load).unwrap_or_default();
        Trust(Arc::new(Mutex::new(Inner {
            file,
            answers,
            read,
            generation: 0,
        })))
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn answers(&self) -> Answers {
        self.inner().answers.clone()
    }

    /// Changes whenever a cached decision must be taken again.
    pub fn generation(&self) -> u64 {
        self.inner().generation
    }

    /// Forgets the cached decisions (folders may have changed on disk).
    pub fn refresh(&self) {
        self.inner().generation += 1;
    }

    /// Reads the answers again if another window changed them.
    pub fn reload_if_changed(&self) -> bool {
        let mut i = self.inner();
        let Some(file) = i.file.clone() else {
            return false;
        };
        let now = modified(&file);
        if now == i.read {
            return false;
        }
        i.read = now;
        i.answers = load(&file);
        i.generation += 1;
        true
    }

    /// Whether git, asked for a repository, answered with a trusted one.
    pub fn is_trusted_repo(&self, root: &Path) -> bool {
        fs::canonicalize(root)
            .is_ok_and(|r| repo_of(&r) == Some(&r) && self.inner().answers.covers(&r))
    }

    /// The untrusted repository that keeps git from running in `dir`.
    pub fn git_blocked(&self, dir: &Path) -> Option<Folder> {
        let dir = fs::canonicalize(dir).ok()?;
        let repo = repo_of(&dir)?;
        (!self.inner().answers.covers(repo)).then(|| Folder {
            path: repo.to_path_buf(),
            subfolders: true,
        })
    }

    /// Where git may run for folder `dir`: its canonical path (the one
    /// checked, so a link never leads git elsewhere), only inside a trusted
    /// repository.
    pub fn git_dir(&self, dir: &Path) -> Option<PathBuf> {
        let dir = fs::canonicalize(dir).ok()?;
        let ok = repo_of(&dir).is_some_and(|r| self.inner().answers.covers(r));
        ok.then_some(dir)
    }

    /// The untrusted folder that keeps a program from working on `file`
    /// with workspace `root` (`project`: `root` was found by a project
    /// file, it is not just the file's folder). `Err(None)`: the folder
    /// cannot be resolved.
    pub fn check(&self, file: &Path, root: &Path, project: bool) -> Result<(), Option<Folder>> {
        let dir = file.parent().ok_or(None)?;
        let dir = fs::canonicalize(dir).map_err(|_| None)?;
        let mut root = fs::canonicalize(root).map_err(|_| None)?;
        let project = project && !is_broad(&root);
        if is_broad(&root) {
            root = dir.clone();
        }
        let answers = &self.inner().answers;
        // The file can be in a repository inside the workspace.
        for d in [repo_of(&dir), Some(root.as_path())].into_iter().flatten() {
            if !answers.covers(d) {
                let repo = repo_of(d);
                return Err(Some(Folder {
                    path: repo.unwrap_or(d).to_path_buf(),
                    subfolders: (project || repo.is_some()) && !is_broad(repo.unwrap_or(d)),
                }));
            }
        }
        Ok(())
    }

    pub fn is_denied(&self, path: &Path) -> bool {
        self.inner().answers.denied.iter().any(|p| p == path)
    }

    /// Trusts `folder`.
    pub fn allow(&self, folder: Folder) {
        self.change(|a| {
            a.remove(&folder.path);
            a.trusted.push(folder);
        });
    }

    /// Does not trust `path` and does not ask about it again.
    pub fn deny(&self, path: &Path) {
        self.change(|a| {
            a.remove(path);
            a.denied.push(path.to_path_buf());
        });
    }

    /// Forgets the answer about `path` (it is asked again).
    pub fn forget(&self, path: &Path) {
        self.change(|a| a.remove(path));
    }

    /// Applies `f` on top of the saved answers (another window may have
    /// changed them). Refused while an AI command runs without approval.
    fn change(&self, f: impl FnOnce(&mut Answers)) {
        if crate::settings::refused_now() {
            return;
        }
        let mut i = self.inner();
        if let Some(file) = i.file.clone() {
            if file.exists() {
                i.answers = load(&file);
            }
            f(&mut i.answers);
            if let Some(d) = file.parent() {
                let _ = fs::create_dir_all(d);
            }
            if let Ok(json) = serde_json::to_vec_pretty(&i.answers) {
                let tmp = file.with_extension("json.tmp");
                if fs::write(&tmp, json).is_ok() {
                    let _ = fs::rename(&tmp, &file);
                }
            }
            i.read = modified(&file);
        } else {
            f(&mut i.answers);
        }
        i.generation += 1;
    }
}

/// `path` as shown to the user (without the Windows `\\?\` prefix).
pub fn shown(path: &Path) -> String {
    let s = path.display().to_string();
    match s.strip_prefix(r"\\?\UNC\") {
        Some(rest) => format!(r"\\{rest}"),
        None => s.strip_prefix(r"\\?\").unwrap_or(&s).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Trust {
        fn git_allowed(&self, dir: &Path) -> bool {
            self.git_dir(dir).is_some()
        }
    }

    fn mk(dir: &Path, sub: &str) -> PathBuf {
        let d = dir.join(sub);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn nothing_is_trusted_until_the_user_says_so_and_it_is_remembered() {
        let t = tempfile::tempdir().unwrap();
        let cfg = mk(t.path(), "cfg");
        let repo = mk(t.path(), "repo");
        mk(&repo, ".git");
        let sub = mk(&repo, "src");
        let trust = Trust::open(Some(cfg.clone()));
        let q = trust.git_blocked(&sub).expect("asked about the repository");
        assert_eq!(q.path, fs::canonicalize(&repo).unwrap());
        assert!(!trust.git_allowed(&sub));
        let g = trust.generation();
        trust.allow(q.clone());
        assert!(trust.generation() > g);
        assert!(trust.git_allowed(&sub) && trust.git_blocked(&sub).is_none());
        assert_eq!(trust.check(&sub.join("a.rs"), &repo, true), Ok(()));
        // Another start of the program.
        let again = Trust::open(Some(cfg.clone()));
        assert!(again.git_allowed(&sub));
        again.forget(&q.path);
        assert!(!again.git_allowed(&sub));
        again.deny(&q.path);
        let last = Trust::open(Some(cfg));
        assert!(last.is_denied(&q.path) && !last.git_allowed(&sub));
    }

    #[test]
    fn a_nested_repository_is_asked_about_on_its_own() {
        let t = tempfile::tempdir().unwrap();
        for outer_is_repo in [true, false] {
            let outer = mk(t.path(), if outer_is_repo { "r" } else { "p" });
            if outer_is_repo {
                mk(&outer, ".git");
            }
            let inner = mk(&outer, "vendor/x");
            fs::write(inner.join(".git"), "gitdir: ../elsewhere").unwrap();
            // A repository without a work tree and one with "commondir".
            let bare = mk(&outer, "docs");
            fs::write(bare.join("HEAD"), "ref: refs/heads/main").unwrap();
            mk(&bare, "objects");
            mk(&bare, "refs");
            let common = mk(&outer, "docs2");
            fs::write(common.join("HEAD"), "ref: refs/heads/main").unwrap();
            fs::write(common.join("commondir"), "../docs").unwrap();
            let trust = Trust::default();
            trust.allow(Folder {
                path: fs::canonicalize(&outer).unwrap(),
                subfolders: true,
            });
            assert_eq!(trust.git_allowed(&outer), outer_is_repo);
            for r in [&inner, &bare, &common] {
                assert!(!trust.git_allowed(r), "{}", r.display());
                let q = trust.check(&r.join("a.rs"), &outer, true).unwrap_err();
                assert_eq!(q.unwrap().path, fs::canonicalize(r).unwrap());
            }
            assert_eq!(trust.check(&outer.join("a.rs"), &outer, true), Ok(()));
        }
    }

    #[test]
    fn a_trusted_inner_repository_does_not_open_the_folder_around_it() {
        let t = tempfile::tempdir().unwrap();
        let outer = mk(t.path(), "outer");
        let inner = mk(&outer, "inner");
        mk(&inner, ".git");
        let trust = Trust::default();
        trust.allow(trust.git_blocked(&inner).unwrap());
        // The project file is in `outer`: the server would start there.
        let q = trust.check(&inner.join("a.rs"), &outer, true).unwrap_err();
        assert_eq!(q.unwrap().path, fs::canonicalize(&outer).unwrap());
    }

    #[test]
    fn loose_files_are_outside_git_and_cover_only_their_folder() {
        let t = tempfile::tempdir().unwrap();
        let d = mk(t.path(), "loose");
        let sub = mk(&d, "sub");
        let trust = Trust::default();
        assert!(trust.git_blocked(&d).is_none() && !trust.git_allowed(&d));
        let q = trust
            .check(&d.join("a.json"), &d, false)
            .unwrap_err()
            .unwrap();
        assert!(!q.subfolders);
        trust.allow(q);
        assert_eq!(trust.check(&d.join("a.json"), &d, false), Ok(()));
        assert!(trust.check(&sub.join("a.json"), &sub, false).is_err());
    }

    /// A `package.json` lying in the user's profile made one answer cover
    /// every folder in it.
    #[test]
    fn broad_folders_never_cover_what_is_inside() {
        let t = tempfile::tempdir().unwrap();
        let temp = fs::canonicalize(std::env::temp_dir()).unwrap();
        let loose = mk(t.path(), "loose");
        let file = loose.join("a.js");
        let own = fs::canonicalize(&loose).unwrap();
        // A saved answer for the temporary folder, a drive, the profile...
        for broad in temp.ancestors() {
            let trust = Trust::default();
            trust.allow(Folder {
                path: broad.to_path_buf(),
                subfolders: true,
            });
            let q = trust.check(&file, &loose, false).unwrap_err().unwrap();
            assert_eq!((q.path, q.subfolders), (own.clone(), false));
        }
        // A project file in a broad folder: only the file's folder is asked
        // about, and programs start there.
        let trust = Trust::default();
        let q = trust.check(&file, &temp, true).unwrap_err().unwrap();
        assert_eq!((q.path, q.subfolders), (own, false));
        let marker = format!("myedit-{}.marker", crate::insert::uuid_v4());
        fs::write(temp.join(&marker), "").unwrap();
        let loose_ws = workspace(&file, std::slice::from_ref(&marker));
        mk(&loose, ".git");
        let repo_ws = workspace(&file, std::slice::from_ref(&marker));
        fs::remove_file(temp.join(&marker)).unwrap();
        assert_eq!(loose_ws, (loose.clone(), false));
        assert_eq!(
            fs::canonicalize(repo_ws.0).unwrap(),
            fs::canonicalize(&loose).unwrap()
        );
        assert!(!repo_ws.1);
        #[cfg(windows)]
        for d in myedit_shell::folders::personal() {
            assert!(is_broad(
                &fs::canonicalize(&d).unwrap_or_else(|_| temp.clone())
            ));
        }
    }

    #[test]
    fn a_change_made_in_another_window_is_noticed() {
        let t = tempfile::tempdir().unwrap();
        let repo = mk(t.path(), "repo");
        mk(&repo, ".git");
        let cfg = Some(mk(t.path(), "cfg"));
        let (a, b) = (Trust::open(cfg.clone()), Trust::open(cfg));
        let q = a.git_blocked(&repo).unwrap();
        a.allow(q.clone());
        assert!(!a.reload_if_changed(), "its own change");
        assert!(b.reload_if_changed() && b.git_allowed(&repo));
        std::thread::sleep(std::time::Duration::from_millis(30));
        a.forget(&q.path);
        assert!(b.reload_if_changed() && !b.git_allowed(&repo));
        assert!(!b.reload_if_changed());
    }

    #[test]
    fn links_are_resolved() {
        let t = tempfile::tempdir().unwrap();
        let good = mk(t.path(), "good");
        mk(&good, ".git");
        let evil = mk(t.path(), "evil");
        mk(&evil, ".git");
        let link = good.join("link");
        #[cfg(windows)]
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&evil)
            .output()
            .is_ok_and(|o| o.status.success());
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(&evil, &link).is_ok();
        assert!(made);
        let trust = Trust::default();
        trust.allow(trust.git_blocked(&good).unwrap());
        assert!(trust.git_allowed(&good) && !trust.git_allowed(&link));
        let q = trust.check(&link.join("a.rs"), &good, true).unwrap_err();
        assert_eq!(q.unwrap().path, fs::canonicalize(&evil).unwrap());
    }

    #[test]
    fn an_ai_command_without_approval_cannot_trust_a_folder() {
        let t = tempfile::tempdir().unwrap();
        mk(t.path(), ".git");
        let trust = Trust::default();
        crate::settings::freeze(true);
        trust.allow(trust.git_blocked(t.path()).unwrap());
        crate::settings::freeze(false);
        crate::settings::take_refused();
        assert!(!trust.git_allowed(t.path()));
    }
}
