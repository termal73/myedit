//! Git integration for My Edit, through the `git` command line.
//!
//! The `git` executable on `PATH` is used for everything: it is the most
//! robust option (same behaviour, credentials, hooks and configuration as
//! the user's own git) and avoids linking libgit2.
//!
//! Safety rules kept by this crate:
//!
//! * nothing writes git configuration (no `git config`, never `--global`);
//! * no identity is injected: `commit` uses the repository's configured
//!   `user.name` / `user.email` (git fails with its own message if there is
//!   none);
//! * destructive operations ([`Repo::discard`]) exist only as explicit
//!   calls; the UI asks for confirmation first. Nothing is ever committed,
//!   pushed or discarded automatically;
//! * `pull` is `--ff-only` and `push` never forces.
//!
//! Every call blocks until git finishes: run them on a background thread.

pub mod diff;

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;

pub use diff::{Hunk, Mark, MarkKind};

/// Text outputs (commit diffs) are cut at this size.
pub const MAX_TEXT_OUTPUT: usize = 4 << 20;

/// Error of a git invocation.
#[derive(Debug)]
pub enum GitError {
    /// `git` could not be started (not installed / not on PATH).
    NotFound,
    Io(io::Error),
    /// git ran and failed: its (trimmed) error output.
    Failed(String),
}

impl fmt::Display for GitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GitError::NotFound => write!(
                f,
                "No se encuentra el programa «git». Instálalo y comprueba que está en el PATH."
            ),
            GitError::Io(e) => write!(f, "No se pudo ejecutar git: {e}"),
            GitError::Failed(s) => write!(f, "{s}"),
        }
    }
}

impl std::error::Error for GitError {}

pub type Result<T> = std::result::Result<T, GitError>;

/// Variables that change the repository or its configuration. Without
/// `GIT_CONFIG_COUNT`, git ignores `GIT_CONFIG_KEY_n` and `GIT_CONFIG_VALUE_n`.
const INHERITED: [&str; 8] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
];

/// Folder above the nearest `.git` around `dir`: git must not look there or
/// higher, or a broken `.git` would lead it to the repository outside.
fn ceiling(dir: &Path) -> Option<PathBuf> {
    let dir = plain(dir);
    let repo = dir
        .ancestors()
        .find(|d| d.join(".git").symlink_metadata().is_ok())?;
    repo.parent().map(Path::to_path_buf)
}

/// Builds a git command with the options every call uses.
/// `git` from an absolute folder of `PATH`. Starting it by name would first
/// look next to our own exe (a portable copy may live in Downloads).
fn git_exe() -> &'static Path {
    static EXE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    EXE.get_or_init(|| {
        let name = if cfg!(windows) { "git.exe" } else { "git" };
        std::env::var_os("PATH")
            .iter()
            .flat_map(std::env::split_paths)
            .filter(|d| d.is_absolute())
            .map(|d| d.join(name))
            .find(|p| p.is_file())
            // Not installed: an absolute path that does not exist, so that
            // starting it reports that.
            .unwrap_or_else(|| std::env::temp_dir().join("myedit-no-git").join(name))
    })
}

fn git_command() -> Command {
    let mut c = Command::new(git_exe());
    // Never wait for a terminal prompt (credentials, editors).
    c.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .env("GIT_EDITOR", ":")
        // Per-invocation option (not written anywhere): file names as UTF-8.
        .args(["-c", "core.quotepath=false"])
        // File names are names: `[id].tsx` never matches `i.tsx`.
        .arg("--literal-pathspecs")
        // The caller only opens repositories the user trusts; even so, no
        // monitor program, no repository hidden in a plain folder and no
        // downloads of missing objects behind the user's back.
        .args(["-c", "core.fsmonitor=false"])
        .args(["-c", "safe.bareRepository=explicit"])
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(Stdio::null());
    // My Edit may have been started from a git hook or a shell with these
    // set: they would point git to another repository or configuration.
    for v in INHERITED {
        c.env_remove(v);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

/// Runs git in `dir` and returns its output (success or not).
fn run_raw(dir: &Path, args: &[&OsStr], input: Option<&[u8]>) -> Result<Output> {
    run_command(git_command(), dir, args, input)
}

fn run_command(
    mut c: Command,
    dir: &Path,
    args: &[&OsStr],
    input: Option<&[u8]>,
) -> Result<Output> {
    if let Some(top) = ceiling(dir) {
        c.env("GIT_CEILING_DIRECTORIES", top);
    }
    c.arg("-C").arg(dir).args(args);
    c.stdout(Stdio::piped()).stderr(Stdio::piped());
    if input.is_some() {
        c.stdin(Stdio::piped());
    }
    let mut child = c.spawn().map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            GitError::NotFound
        } else {
            GitError::Io(e)
        }
    })?;
    if let Some(data) = input {
        // Write from a thread: git may fill stdout before reading stdin.
        let mut stdin = child.stdin.take().expect("stdin piped");
        let data = data.to_vec();
        let writer = std::thread::spawn(move || {
            let _ = stdin.write_all(&data);
        });
        let out = child.wait_with_output().map_err(GitError::Io)?;
        let _ = writer.join();
        return Ok(out);
    }
    child.wait_with_output().map_err(GitError::Io)
}

fn os<'a>(args: &[&'a str]) -> Vec<&'a OsStr> {
    args.iter().map(|s| OsStr::new(*s)).collect()
}

/// Runs git and returns stdout, or [`GitError::Failed`] with stderr.
fn run(dir: &Path, args: &[&OsStr], input: Option<&[u8]>) -> Result<Vec<u8>> {
    let out = run_raw(dir, args, input)?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(failure(&out))
    }
}

fn failure(out: &Output) -> GitError {
    let mut msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if msg.is_empty() {
        msg = String::from_utf8_lossy(&out.stdout).trim().to_string();
    }
    if msg.is_empty() {
        msg = format!("git terminó con el código {:?}", out.status.code());
    }
    GitError::Failed(msg)
}

fn text(b: Vec<u8>) -> String {
    match String::from_utf8(b) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}

/// Whether the `git` program can be run (cached after the first call).
pub fn git_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        git_command()
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

/// A file as git sees it: its repository and its path inside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoFile {
    pub repo: Repo,
    /// Path relative to the work tree root, with `/` separators.
    pub rel: String,
    /// The file is tracked (in the index).
    pub tracked: bool,
}

/// One work tree.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Repo {
    root: PathBuf,
}

/// Change of a file (`git status --porcelain`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusEntry {
    /// Path relative to the root (`/` separators).
    pub path: String,
    /// Old path of a rename or copy.
    pub orig: Option<String>,
    /// Index status letter (`' '`, `M`, `A`, `D`, `R`, `C`, `U`, `?`).
    pub index: char,
    /// Work tree status letter.
    pub worktree: char,
}

impl StatusEntry {
    pub fn is_untracked(&self) -> bool {
        self.index == '?'
    }

    pub fn is_conflicted(&self) -> bool {
        matches!(
            (self.index, self.worktree),
            ('U', _) | (_, 'U') | ('A', 'A') | ('D', 'D')
        )
    }

    /// Has changes in the index (staged).
    pub fn is_staged(&self) -> bool {
        !matches!(self.index, ' ' | '?' | '!') && !self.is_conflicted()
    }

    /// Has changes in the work tree not yet staged (or is untracked).
    pub fn is_unstaged(&self) -> bool {
        self.worktree != ' ' || self.is_untracked()
    }

    /// Short Spanish description of the change.
    pub fn describe(&self) -> &'static str {
        if self.is_untracked() {
            return "sin seguimiento";
        }
        if self.is_conflicted() {
            return "en conflicto";
        }
        let c = if self.index != ' ' {
            self.index
        } else {
            self.worktree
        };
        match c {
            'M' | 'T' => "modificado",
            'A' => "añadido",
            'D' => "eliminado",
            'R' => "renombrado",
            'C' => "copiado",
            _ => "cambiado",
        }
    }
}

/// One commit of the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    pub hash: String,
    pub short: String,
    pub parents: Vec<String>,
    pub author: String,
    pub email: String,
    /// `YYYY-MM-DD HH:MM` in the author's time zone.
    pub date: String,
    pub subject: String,
}

/// A file changed by a commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitFile {
    /// `A`, `M`, `D`, `R`, `C`, `T`...
    pub status: char,
    pub path: String,
    pub orig: Option<String>,
}

/// A local branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Branch {
    pub name: String,
    pub current: bool,
}

/// One blamed line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlameLine {
    /// 0-based line of the blamed text.
    pub line: u64,
    pub hash: String,
    pub author: String,
    /// Seconds since the epoch.
    pub time: i64,
    pub summary: String,
    /// The line is not committed yet (local change).
    pub uncommitted: bool,
}

/// Remote operations offered by the Git panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteOp {
    Fetch,
    Pull,
    Push,
}

impl RemoteOp {
    pub fn label(self) -> &'static str {
        match self {
            RemoteOp::Fetch => "fetch",
            RemoteOp::Pull => "pull",
            RemoteOp::Push => "push",
        }
    }
}

/// Result of a command whose output is shown to the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandOutput {
    pub ok: bool,
    /// stdout and stderr together.
    pub text: String,
}

impl Repo {
    /// The repository whose work tree contains `path` (a file or folder).
    pub fn discover(path: &Path) -> Option<Repo> {
        let path = &plain(path);
        let dir = if path.is_dir() {
            path.to_path_buf()
        } else {
            path.parent()?.to_path_buf()
        };
        let out = run(&dir, &os(&["rev-parse", "--show-toplevel"]), None).ok()?;
        let root = text(out).trim().to_string();
        if root.is_empty() {
            return None;
        }
        Some(Repo {
            root: PathBuf::from(root),
        })
    }

    /// Repository of `root` without checking it (tests, known roots).
    pub fn at(root: impl Into<PathBuf>) -> Repo {
        Repo { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Absolute path of a repository-relative path.
    pub fn abs(&self, rel: &str) -> PathBuf {
        let mut p = self.root.clone();
        for part in rel.split('/') {
            p.push(part);
        }
        p
    }

    fn git(&self, args: &[&str]) -> Result<Vec<u8>> {
        run(&self.root, &os(args), None)
    }

    fn git_out(&self, args: &[&str]) -> Result<CommandOutput> {
        // Asked for by the user: switching or pulling in a partial clone
        // needs the objects it left out.
        let mut c = git_command();
        c.env_remove("GIT_NO_LAZY_FETCH");
        let out = run_command(c, &self.root, &os(args), None)?;
        let mut t = text(out.stdout);
        let err = text(out.stderr);
        if !err.trim().is_empty() {
            if !t.is_empty() && !t.ends_with('\n') {
                t.push('\n');
            }
            t += &err;
        }
        Ok(CommandOutput {
            ok: out.status.success(),
            text: t.trim_end().to_string(),
        })
    }

    /// Whether HEAD points to a commit (false in a new, empty repository).
    pub fn has_head(&self) -> bool {
        self.git(&["rev-parse", "--verify", "-q", "HEAD"]).is_ok()
    }

    /// Current branch name, or `None` on a detached HEAD.
    pub fn current_branch(&self) -> Option<String> {
        let s = text(self.git(&["symbolic-ref", "-q", "--short", "HEAD"]).ok()?);
        let s = s.trim();
        (!s.is_empty()).then(|| s.to_string())
    }

    /// Changed files (`git status`), untracked files listed one by one.
    pub fn status(&self) -> Result<Vec<StatusEntry>> {
        let out = self.git(&[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            // Never runs git inside a submodule: it is another repository.
            "--ignore-submodules=dirty",
        ])?;
        Ok(parse_status(&text(out)))
    }

    /// `git add` of one path (also records deletions).
    pub fn stage(&self, path: &str) -> Result<()> {
        self.git(&["add", "-A", "--", path]).map(|_| ())
    }

    /// Removes one path from the index, keeping the work tree file.
    pub fn unstage(&self, path: &str) -> Result<()> {
        if self.has_head() {
            self.git(&["restore", "--staged", "--", path]).map(|_| ())
        } else {
            self.git(&["rm", "--cached", "-q", "-r", "--", path])
                .map(|_| ())
        }
    }

    /// DESTRUCTIVE: throws away the changes of one entry (the file goes back
    /// to its HEAD version; an untracked or newly added file is deleted).
    /// The UI must ask for confirmation before calling this.
    pub fn discard(&self, e: &StatusEntry) -> Result<()> {
        if e.is_untracked() {
            return self.git(&["clean", "-f", "-q", "--", &e.path]).map(|_| ());
        }
        let in_head = self.has_head()
            && self
                .git(&["cat-file", "-e", &format!("HEAD:{}", e.path)])
                .is_ok();
        if !in_head {
            // Added (never committed): drop it from the index and disk.
            return self.git(&["rm", "-f", "-q", "--", &e.path]).map(|_| ());
        }
        if let Some(orig) = &e.orig {
            self.git(&[
                "restore",
                "--source=HEAD",
                "--staged",
                "--worktree",
                "--",
                orig,
            ])?;
        }
        self.git(&[
            "restore",
            "--source=HEAD",
            "--staged",
            "--worktree",
            "--",
            &e.path,
        ])
        .map(|_| ())
    }

    /// Whether anything is staged.
    pub fn has_staged(&self) -> Result<bool> {
        let out = run_raw(&self.root, &os(&["diff", "--cached", "--quiet"]), None)?;
        match out.status.code() {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err(failure(&out)),
        }
    }

    /// Commits the staged changes with `message` (identity: the
    /// repository's configuration; hooks run as usual).
    pub fn commit(&self, message: &str) -> Result<CommandOutput> {
        if message.trim().is_empty() {
            return Err(GitError::Failed("El mensaje del commit está vacío".into()));
        }
        if !self.has_staged()? {
            return Err(GitError::Failed(
                "No hay cambios preparados (stage) para confirmar".into(),
            ));
        }
        let out = run_raw(
            &self.root,
            &os(&["commit", "-F", "-"]),
            Some(message.as_bytes()),
        )?;
        let mut t = text(out.stdout);
        t += &text(out.stderr);
        if out.status.success() {
            Ok(CommandOutput {
                ok: true,
                text: t.trim_end().to_string(),
            })
        } else {
            Err(GitError::Failed(t.trim().to_string()))
        }
    }

    /// Up to `limit` commits of HEAD, skipping the first `skip`.
    pub fn log(&self, limit: usize, skip: usize) -> Result<Vec<Commit>> {
        if !self.has_head() {
            return Ok(Vec::new());
        }
        let out = self.git(&[
            "log",
            "-z",
            "--format=%H%x1f%h%x1f%P%x1f%an%x1f%ae%x1f%ad%x1f%s",
            "--date=format:%Y-%m-%d %H:%M",
            &format!("-n{limit}"),
            &format!("--skip={skip}"),
            "HEAD",
            "--",
        ])?;
        Ok(text(out)
            .split('\0')
            .filter_map(|rec| {
                let rec = rec.trim_start_matches('\n');
                let f: Vec<&str> = rec.split('\x1f').collect();
                (f.len() == 7).then(|| Commit {
                    hash: f[0].into(),
                    short: f[1].into(),
                    parents: f[2].split_whitespace().map(String::from).collect(),
                    author: f[3].into(),
                    email: f[4].into(),
                    date: f[5].into(),
                    subject: f[6].into(),
                })
            })
            .collect())
    }

    /// Files changed by commit `c` (against its first parent).
    pub fn commit_files(&self, c: &Commit) -> Result<Vec<CommitFile>> {
        let out = match c.parents.first() {
            Some(p) => self.git(&[
                "diff-tree",
                "-r",
                "-z",
                "-M",
                "--name-status",
                "--no-commit-id",
                p,
                &c.hash,
            ])?,
            None => self.git(&[
                "diff-tree",
                "-r",
                "-z",
                "-M",
                "--root",
                "--name-status",
                "--no-commit-id",
                &c.hash,
            ])?,
        };
        Ok(parse_name_status(&text(out)))
    }

    /// The patch of commit `c` (against its first parent), optionally of
    /// one file only, cut at [`MAX_TEXT_OUTPUT`].
    pub fn commit_diff(&self, c: &Commit, path: Option<&str>) -> Result<String> {
        let mut args: Vec<String> = vec![
            "show".into(),
            "--format=fuller".into(),
            "--patch".into(),
            "--stat".into(),
            "-M".into(),
            "--no-color".into(),
        ];
        if c.parents.len() > 1 {
            // Diff against the first parent (works on old git too).
            args.push("-m".into());
            args.push("--first-parent".into());
        }
        args.push(c.hash.clone());
        args.push("--".into());
        if let Some(p) = path {
            args.push(p.into());
        }
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut s = text(self.git(&refs)?);
        if s.len() > MAX_TEXT_OUTPUT {
            let mut cut = MAX_TEXT_OUTPUT;
            while !s.is_char_boundary(cut) {
                cut -= 1;
            }
            s.truncate(cut);
            s += "\n[… salida recortada]\n";
        }
        Ok(s)
    }

    /// Local branches.
    pub fn branches(&self) -> Result<Vec<Branch>> {
        let out = self.git(&[
            "for-each-ref",
            "--format=%(HEAD)%(refname:short)",
            "refs/heads",
        ])?;
        Ok(text(out)
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| {
                let (mark, name) = l.split_at(1);
                Branch {
                    name: name.to_string(),
                    current: mark == "*",
                }
            })
            .collect())
    }

    /// Checks that `name` is a valid new branch name.
    pub fn check_branch_name(&self, name: &str) -> Result<()> {
        if name.trim().is_empty() || name.starts_with('-') {
            return Err(GitError::Failed("Nombre de rama no válido".into()));
        }
        self.git(&["check-ref-format", "--branch", name])
            .map(|_| ())
            .map_err(|_| GitError::Failed(format!("«{name}» no es un nombre de rama válido")))
    }

    /// Switches to an existing branch (git refuses when local changes would
    /// be overwritten; nothing is discarded).
    pub fn switch(&self, name: &str) -> Result<CommandOutput> {
        self.check_branch_name(name)?;
        let o = self.git_out(&["switch", name])?;
        if o.ok {
            Ok(o)
        } else {
            Err(GitError::Failed(o.text))
        }
    }

    /// Creates branch `name` at HEAD and switches to it.
    pub fn create_branch(&self, name: &str) -> Result<CommandOutput> {
        self.check_branch_name(name)?;
        let o = self.git_out(&["switch", "-c", name])?;
        if o.ok {
            Ok(o)
        } else {
            Err(GitError::Failed(o.text))
        }
    }

    /// Fetch, pull (fast-forward only) or push (never forced). The output
    /// is returned whether it worked or not.
    pub fn remote(&self, op: RemoteOp) -> Result<CommandOutput> {
        match op {
            RemoteOp::Fetch => self.git_out(&["fetch"]),
            RemoteOp::Pull => self.git_out(&["pull", "--ff-only"]),
            RemoteOp::Push => self.git_out(&["push"]),
        }
    }

    /// Size of `rel` in HEAD, `None` when it is not there.
    pub fn head_size(&self, rel: &str) -> Option<u64> {
        let s = self.git(&["cat-file", "-s", &format!("HEAD:{rel}")]).ok()?;
        Some(text(s).trim().parse::<u64>().unwrap_or(u64::MAX))
    }

    /// Content of `rel` in HEAD; `Ok(None)` when it is not in HEAD or is
    /// bigger than `max_bytes`.
    pub fn head_blob(&self, rel: &str, max_bytes: u64) -> Result<Option<Vec<u8>>> {
        match self.head_size(rel) {
            Some(n) if n <= max_bytes => self
                .git(&["cat-file", "blob", &format!("HEAD:{rel}")])
                .map(Some),
            _ => Ok(None),
        }
    }

    /// `git diff HEAD -- rel` of the file on disk (used above the size cap
    /// of the in-memory diff).
    pub fn diff_head_file(&self, rel: &str) -> Result<String> {
        let base = if self.has_head() { "HEAD" } else { "--cached" };
        let mut s = text(self.git(&[
            "diff",
            "--no-color",
            "--ignore-submodules=dirty",
            base,
            "--",
            rel,
        ])?);
        if s.len() > MAX_TEXT_OUTPUT {
            let mut cut = MAX_TEXT_OUTPUT;
            while !s.is_char_boundary(cut) {
                cut -= 1;
            }
            s.truncate(cut);
            s += "\n[… salida recortada]\n";
        }
        Ok(s)
    }

    /// Blame of lines `lines` (0-based, end exclusive) of `rel`. With
    /// `contents` the given text is blamed instead of the file on disk
    /// (unsaved edits show as not committed).
    pub fn blame(
        &self,
        rel: &str,
        lines: std::ops::Range<u64>,
        contents: Option<&[u8]>,
    ) -> Result<Vec<BlameLine>> {
        if lines.is_empty() {
            return Ok(Vec::new());
        }
        let range = format!("-L{},{}", lines.start + 1, lines.end);
        let mut args = vec!["blame", "--porcelain", &range];
        if contents.is_some() {
            args.extend(["--contents", "-"]);
        }
        args.extend(["--", rel]);
        let out = run(&self.root, &os(&args), contents)?;
        Ok(parse_blame(&text(out)))
    }
}

/// The repository of file `path` and its repository-relative name; `None`
/// outside a work tree (or without git).
pub fn locate(path: &Path) -> Option<RepoFile> {
    let path = &plain(path);
    let dir = path.parent()?;
    let name = path.file_name()?;
    let repo = Repo::discover(dir)?;
    // ls-files --full-name gives the exact relative spelling git uses (and
    // tells whether the file is tracked).
    let out = run(
        dir,
        &[
            OsStr::new("ls-files"),
            OsStr::new("--full-name"),
            OsStr::new("-z"),
            OsStr::new("--"),
            name,
        ],
        None,
    )
    .ok()?;
    let listed = text(out);
    let listed = listed.trim_end_matches('\0');
    if !listed.is_empty() {
        return Some(RepoFile {
            repo,
            rel: listed.split('\0').next().unwrap_or(listed).to_string(),
            tracked: true,
        });
    }
    // Untracked: relative path from the prefix git reports for the folder.
    let prefix = run(dir, &os(&["rev-parse", "--show-prefix"]), None).ok()?;
    let prefix = text(prefix).trim().to_string();
    Some(RepoFile {
        repo,
        rel: format!("{prefix}{}", name.to_string_lossy()),
        tracked: false,
    })
}

/// path without the Windows verbatim prefix (`\\?\`), which git cannot
/// use as a working directory.
fn plain(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

fn parse_status(s: &str) -> Vec<StatusEntry> {
    let mut out = Vec::new();
    let mut it = s.split('\0');
    while let Some(rec) = it.next() {
        if rec.len() < 4 {
            continue;
        }
        let mut ch = rec.chars();
        let index = ch.next().unwrap_or(' ');
        let worktree = ch.next().unwrap_or(' ');
        let path = rec[3..].to_string();
        let orig = if matches!(index, 'R' | 'C') {
            it.next().map(String::from)
        } else {
            None
        };
        if index == '!' {
            continue;
        }
        out.push(StatusEntry {
            path,
            orig,
            index,
            worktree,
        });
    }
    out
}

fn parse_name_status(s: &str) -> Vec<CommitFile> {
    let mut out = Vec::new();
    let mut it = s.split('\0').filter(|p| !p.is_empty());
    while let Some(st) = it.next() {
        let status = st.chars().next().unwrap_or('?');
        if matches!(status, 'R' | 'C') {
            let orig = it.next().map(String::from);
            if let Some(p) = it.next() {
                out.push(CommitFile {
                    status,
                    path: p.into(),
                    orig,
                });
            }
        } else if let Some(p) = it.next() {
            out.push(CommitFile {
                status,
                path: p.into(),
                orig: None,
            });
        }
    }
    out
}

fn parse_blame(s: &str) -> Vec<BlameLine> {
    #[derive(Default, Clone)]
    struct Info {
        author: String,
        time: i64,
        summary: String,
    }
    let mut infos: HashMap<String, Info> = HashMap::new();
    let mut out = Vec::new();
    let mut cur: Option<(String, u64)> = None;
    for line in s.split('\n') {
        if line.starts_with('\t') {
            if let Some((hash, final_line)) = cur.take() {
                let info = infos.get(&hash).cloned().unwrap_or_default();
                let uncommitted = hash.bytes().all(|b| b == b'0');
                out.push(BlameLine {
                    line: final_line.saturating_sub(1),
                    hash,
                    author: info.author,
                    time: info.time,
                    summary: info.summary,
                    uncommitted,
                });
            }
            continue;
        }
        let mut parts = line.splitn(2, ' ');
        let first = parts.next().unwrap_or("");
        let rest = parts.next().unwrap_or("");
        if first.len() == 40 && first.bytes().all(|b| b.is_ascii_hexdigit()) {
            let final_line = rest
                .split(' ')
                .nth(1)
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            infos.entry(first.to_string()).or_default();
            cur = Some((first.to_string(), final_line));
        } else if let Some((hash, _)) = &cur {
            let info = infos.entry(hash.clone()).or_default();
            match first {
                "author" => info.author = rest.to_string(),
                "author-time" => info.time = rest.parse().unwrap_or(0),
                "summary" => info.summary = rest.to_string(),
                _ => {}
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_parsing() {
        let s = " M src/a.rs\0A  b.txt\0R  new.txt\0old.txt\0?? dir/c d.txt\0UU x\0";
        let e = parse_status(s);
        assert_eq!(e.len(), 5);
        assert_eq!(e[0].path, "src/a.rs");
        assert!(e[0].is_unstaged() && !e[0].is_staged());
        assert!(e[1].is_staged() && !e[1].is_unstaged());
        assert_eq!(e[2].orig.as_deref(), Some("old.txt"));
        assert_eq!(e[2].describe(), "renombrado");
        assert!(e[3].is_untracked());
        assert_eq!(e[3].path, "dir/c d.txt");
        assert!(e[4].is_conflicted() && !e[4].is_staged());
    }

    #[test]
    fn name_status_parsing() {
        let s = "M\0a.rs\0R100\0old\0new\0D\0gone\0";
        let f = parse_name_status(s);
        assert_eq!(f.len(), 3);
        assert_eq!(f[1].status, 'R');
        assert_eq!(f[1].path, "new");
        assert_eq!(f[1].orig.as_deref(), Some("old"));
        assert_eq!(f[2].path, "gone");
    }

    #[test]
    fn blame_parsing() {
        let h1 = "1".repeat(40);
        let h0 = "0".repeat(40);
        let s = format!(
            "{h1} 1 1 2\nauthor Ana\nauthor-time 1700000000\nsummary primero\nfilename f\n\tuno\n\
             {h1} 2 2\n\tdos\n{h0} 3 3 1\nauthor Not Committed Yet\nauthor-time 1800000000\nsummary Version of f\n\ttres\n"
        );
        let b = parse_blame(&s);
        assert_eq!(b.len(), 3);
        assert_eq!(b[0].author, "Ana");
        assert_eq!(b[1].line, 1);
        assert_eq!(b[1].summary, "primero");
        assert!(!b[1].uncommitted);
        assert!(b[2].uncommitted);
        assert_eq!(b[2].line, 2);
    }
}
