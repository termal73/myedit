//! Language server configuration: the built-in table of well-known servers,
//! user overrides (from `settings.json`), language detection by file name,
//! executable lookup on `PATH` (no downloads, ever) and workspace roots.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One language server.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// Unique name; a user entry with the name of a built-in one replaces
    /// the fields it sets.
    pub name: String,
    /// LSP language ids it serves (`rust`, `typescript`, `python`...).
    pub languages: Vec<String>,
    /// Executable: a name looked up on `PATH` or a full path.
    pub command: String,
    pub args: Vec<String>,
    /// `initializationOptions` of the `initialize` request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub init_options: Option<Value>,
    /// Answer to `workspace/configuration` (looked up by section).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings: Option<Value>,
    /// Files whose presence marks the workspace root.
    pub root_markers: Vec<String>,
    /// Extra environment variables for the process.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub env: std::collections::BTreeMap<String, String>,
    pub enabled: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            name: String::new(),
            languages: Vec::new(),
            command: String::new(),
            args: Vec::new(),
            init_options: None,
            settings: None,
            root_markers: Vec::new(),
            env: Default::default(),
            enabled: true,
        }
    }
}

fn server(name: &str, langs: &[&str], cmd: &str, args: &[&str], markers: &[&str]) -> ServerConfig {
    ServerConfig {
        name: name.into(),
        languages: langs.iter().map(|s| s.to_string()).collect(),
        command: cmd.into(),
        args: args.iter().map(|s| s.to_string()).collect(),
        root_markers: markers.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    }
}

/// Well-known servers, tried when their executable is on `PATH`.
pub fn default_servers() -> Vec<ServerConfig> {
    vec![
        server(
            "rust-analyzer",
            &["rust"],
            "rust-analyzer",
            &[],
            &["Cargo.toml", "rust-project.json"],
        ),
        server(
            "typescript-language-server",
            &[
                "typescript",
                "typescriptreact",
                "javascript",
                "javascriptreact",
            ],
            "typescript-language-server",
            &["--stdio"],
            &["tsconfig.json", "jsconfig.json", "package.json"],
        ),
        server(
            "pyright",
            &["python"],
            "pyright-langserver",
            &["--stdio"],
            &[
                "pyproject.toml",
                "pyrightconfig.json",
                "setup.py",
                "requirements.txt",
            ],
        ),
        server(
            "pylsp",
            &["python"],
            "pylsp",
            &[],
            &["pyproject.toml", "setup.py"],
        ),
        server(
            "clangd",
            &["c", "cpp"],
            "clangd",
            &[],
            &["compile_commands.json", "compile_flags.txt", ".clangd"],
        ),
        server("gopls", &["go"], "gopls", &[], &["go.mod", "go.work"]),
        server(
            "vscode-json-language-server",
            &["json", "jsonc"],
            "vscode-json-language-server",
            &["--stdio"],
            &["package.json"],
        ),
        server(
            "vscode-css-language-server",
            &["css", "scss", "less"],
            "vscode-css-language-server",
            &["--stdio"],
            &["package.json"],
        ),
        server(
            "vscode-html-language-server",
            &["html"],
            "vscode-html-language-server",
            &["--stdio"],
            &["package.json"],
        ),
    ]
}

/// The built-in servers with the user's entries applied: an entry with an
/// existing name replaces that server's non-default fields; a new name is
/// added (user servers come first, so they win for their languages).
pub fn merge_servers(user: &[Value]) -> Vec<ServerConfig> {
    let mut out = default_servers();
    let mut extra = Vec::new();
    for v in user {
        let Some(name) = v.get("name").and_then(Value::as_str) else {
            continue;
        };
        match out.iter_mut().find(|s| s.name == name) {
            Some(s) => {
                // Field-by-field so `{"name": "clangd", "args": [...]}` keeps
                // the rest of the built-in entry.
                let mut base = serde_json::to_value(&*s).unwrap_or(Value::Null);
                if let (Some(b), Some(o)) = (base.as_object_mut(), v.as_object()) {
                    for (k, val) in o {
                        b.insert(k.clone(), val.clone());
                    }
                }
                if let Ok(c) = serde_json::from_value::<ServerConfig>(base) {
                    *s = c;
                }
            }
            None => {
                if let Ok(c) = serde_json::from_value::<ServerConfig>(v.clone()) {
                    if !c.command.is_empty() {
                        extra.push(c);
                    }
                }
            }
        }
    }
    extra.extend(out);
    extra
}

/// LSP language id of a file, from its name.
pub fn language_for_path(path: &Path) -> Option<&'static str> {
    let name = path.file_name()?.to_string_lossy().to_lowercase();
    if name == "cmakelists.txt" {
        return Some("cmake");
    }
    let ext = name.rsplit_once('.').map(|(_, e)| e)?;
    Some(match ext {
        "rs" => "rust",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "typescriptreact",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "javascriptreact",
        "py" | "pyw" | "pyi" => "python",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" | "ipp" | "inl" => "cpp",
        "go" => "go",
        "json" => "json",
        "jsonc" | "code-snippets" => "jsonc",
        "css" => "css",
        "scss" => "scss",
        "less" => "less",
        "html" | "htm" | "xhtml" => "html",
        "md" | "markdown" => "markdown",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "xml" | "xsd" | "xsl" | "svg" => "xml",
        "sh" | "bash" => "shellscript",
        "ps1" | "psm1" => "powershell",
        "sql" => "sql",
        "java" => "java",
        "cs" => "csharp",
        "lua" => "lua",
        "rb" => "ruby",
        "php" => "php",
        "bat" | "cmd" => "bat",
        _ => return None,
    })
}

/// Full path of an executable: `cmd` itself when it is a path that exists,
/// else the first match on `PATH` (with the `PATHEXT` extensions on
/// Windows, so npm's `.cmd` shims are found).
pub fn find_executable(cmd: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    find_executable_in(cmd, &path)
}

pub fn find_executable_in(cmd: &str, path_var: &std::ffi::OsStr) -> Option<PathBuf> {
    if cmd.is_empty() {
        return None;
    }
    let p = Path::new(cmd);
    let exts: Vec<String> = if cfg!(windows) {
        let pe = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        let mut v = vec![String::new()];
        v.extend(
            pe.split(';')
                .filter(|e| !e.is_empty())
                .map(str::to_lowercase),
        );
        v
    } else {
        vec![String::new()]
    };
    let try_file = |base: &Path| -> Option<PathBuf> {
        for e in &exts {
            let mut s = base.as_os_str().to_owned();
            s.push(e);
            let f = PathBuf::from(s);
            if f.is_file() && (cfg!(windows) || !e.is_empty() || is_executable(&f)) {
                // On Windows a bare name without extension is not runnable.
                if cfg!(windows) && e.is_empty() && f.extension().is_none() {
                    continue;
                }
                return Some(f);
            }
        }
        None
    };
    if p.components().count() > 1 || p.is_absolute() {
        return try_file(p);
    }
    std::env::split_paths(path_var)
        // A relative entry depends on the current folder (the project's).
        .filter(|dir| dir.is_absolute())
        .find_map(|dir| try_file(&dir.join(cmd)))
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata()
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(_: &Path) -> bool {
    true
}

/// Workspace root of `file`: the nearest ancestor folder that contains one
/// of `markers` (or `.git`), else the file's folder.
pub fn find_root(file: &Path, markers: &[String]) -> PathBuf {
    let dir = file.parent().unwrap_or(file).to_path_buf();
    let mut git = None;
    for d in dir.ancestors() {
        if markers.iter().any(|m| d.join(m).exists()) {
            return d.to_path_buf();
        }
        if git.is_none() && d.join(".git").exists() {
            git = Some(d.to_path_buf());
        }
    }
    git.unwrap_or(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn languages_by_extension() {
        assert_eq!(language_for_path(Path::new("a/b/main.rs")), Some("rust"));
        assert_eq!(
            language_for_path(Path::new("X.TSX")),
            Some("typescriptreact")
        );
        assert_eq!(language_for_path(Path::new("x.hpp")), Some("cpp"));
        assert_eq!(
            language_for_path(Path::new("CMakeLists.txt")),
            Some("cmake")
        );
        assert_eq!(language_for_path(Path::new("notas.txt")), None);
        assert_eq!(language_for_path(Path::new("Makefile")), None);
    }

    #[test]
    fn user_entries_override_and_extend() {
        let user = vec![
            json!({"name": "clangd", "args": ["--background-index"]}),
            json!({"name": "mi-servidor", "languages": ["lua"], "command": "lua-ls"}),
            json!({"name": "rust-analyzer", "enabled": false}),
            json!({"languages": ["x"]}),
        ];
        let s = merge_servers(&user);
        assert_eq!(s[0].name, "mi-servidor");
        let clangd = s.iter().find(|c| c.name == "clangd").unwrap();
        assert_eq!(clangd.args, ["--background-index"]);
        assert_eq!(clangd.command, "clangd");
        assert_eq!(clangd.languages, ["c", "cpp"]);
        assert!(
            !s.iter()
                .find(|c| c.name == "rust-analyzer")
                .unwrap()
                .enabled
        );
        assert_eq!(s.len(), default_servers().len() + 1);
    }

    #[test]
    fn executables_and_roots() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let name = if cfg!(windows) {
            "fake-ls.cmd"
        } else {
            "fake-ls"
        };
        std::fs::write(bin.join(name), "echo").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        let pv = std::env::join_paths([bin.clone()]).unwrap();
        assert_eq!(find_executable_in("fake-ls", &pv), Some(bin.join(name)));
        assert_eq!(find_executable_in("missing-ls", &pv), None);

        let proj = dir.path().join("proj");
        std::fs::create_dir_all(proj.join("src/deep")).unwrap();
        std::fs::write(proj.join("Cargo.toml"), "").unwrap();
        let f = proj.join("src/deep/a.rs");
        assert_eq!(find_root(&f, &["Cargo.toml".into()]), proj);
        assert_eq!(find_root(&f, &["nothing".into()]), proj.join("src/deep"));
    }
}
