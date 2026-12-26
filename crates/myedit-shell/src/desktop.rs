//! Linux desktop integration: the `.desktop` entry (file types it opens and
//! the `x-scheme-handler/myedit` URI scheme) written to
//! `$XDG_DATA_HOME/applications` (by default `~/.local/share/applications`).
//! Pure file operations, so they are tested on every platform.

use std::io;
use std::path::{Path, PathBuf};

/// MIME types My Edit declares (the packaged `.desktop` file uses the same
/// list; a test in the app checks they match).
pub const MIME_TYPES: &[&str] = &[
    "text/plain",
    "text/csv",
    "text/tab-separated-values",
    "text/x-log",
    "text/markdown",
    "text/xml",
    "text/html",
    "text/css",
    "text/x-csrc",
    "text/x-chdr",
    "text/x-c++src",
    "text/x-java",
    "text/x-python",
    "text/x-rust",
    "text/x-sql",
    "text/x-yaml",
    "text/x-ini",
    "text/x-shellscript",
    "application/json",
    "application/x-ndjson",
    "application/xml",
    "application/x-yaml",
    "application/sql",
    "application/javascript",
    "application/x-shellscript",
    "x-scheme-handler/myedit",
];

/// File name of the entry (its id for `xdg-mime`).
pub const DESKTOP_FILE: &str = "myedit.desktop";

/// The `.desktop` entry for `exec` (the binary or AppImage; quoted when it
/// contains spaces) with icon `icon` (a name or an absolute path).
pub fn entry(exec: &str, icon: &str) -> String {
    // Quoted as the specification asks: `"`, `` ` ``, `$` and `\` escaped
    // for the command line, then every backslash again for the key file;
    // `%` doubled (field codes). A control character would start a new key.
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+".contains(c);
    let exec = if exec.chars().all(plain) {
        exec.to_string()
    } else {
        let mut q = String::new();
        for c in exec.chars().filter(|c| !c.is_control()) {
            match c {
                '"' | '`' | '$' => q.extend(["\\\\", c.encode_utf8(&mut [0; 4])]),
                '\\' => q.push_str("\\\\\\\\"),
                '%' => q.push_str("%%"),
                _ => q.push(c),
            }
        }
        format!("\"{q}\"")
    };
    format!(
        "[Desktop Entry]\n\
Type=Application\n\
Name=My Edit\n\
GenericName=Text Editor\n\
GenericName[es]=Editor de texto\n\
Comment=Text editor for huge files\n\
Comment[es]=Editor de texto para archivos enormes\n\
Exec={exec} %U\n\
Icon={icon}\n\
Terminal=false\n\
Categories=Utility;TextEditor;Development;\n\
MimeType={};\n\
Keywords=text;editor;log;json;large;huge;\n\
StartupNotify=true\n\
StartupWMClass=MyEdit\n",
        MIME_TYPES.join(";")
    )
}

/// `$XDG_DATA_HOME/applications`, else `~/.local/share/applications`.
pub fn applications_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|h| !h.is_empty())
                .map(|h| PathBuf::from(h).join(".local/share"))
        })
        .map(|d| d.join("applications"))
}

/// Writes the entry into `dir`; returns its path.
pub fn install(dir: &Path, exec: &str, icon: &str) -> io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let p = dir.join(DESKTOP_FILE);
    std::fs::write(&p, entry(exec, icon))?;
    Ok(p)
}

/// Removes the entry from `dir` (no error when it is not there).
pub fn uninstall(dir: &Path) -> io::Result<()> {
    match std::fs::remove_file(dir.join(DESKTOP_FILE)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Whether `dir` has our entry.
pub fn installed(dir: &Path) -> bool {
    dir.join(DESKTOP_FILE).is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_lists_types_and_scheme() {
        let e = entry("/opt/My Edit/MyEdit.AppImage", "myedit");
        assert!(
            e.contains("Exec=\"/opt/My Edit/MyEdit.AppImage\" %U\n"),
            "{e}"
        );
        assert!(e.contains("x-scheme-handler/myedit;"));
        assert!(e.contains("MimeType=text/plain;"));
        assert!(entry("myedit", "myedit").contains("Exec=myedit %U\n"));
    }

    #[test]
    fn install_and_remove() {
        let dir = std::env::temp_dir().join(format!("myedit-desktop-{}", std::process::id()));
        let p = install(&dir, "/usr/bin/myedit", "myedit").unwrap();
        assert!(installed(&dir));
        assert!(std::fs::read_to_string(&p)
            .unwrap()
            .starts_with("[Desktop Entry]"));
        uninstall(&dir).unwrap();
        assert!(!installed(&dir));
        uninstall(&dir).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
