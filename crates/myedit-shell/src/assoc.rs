//! Per-user registration of My Edit in the Windows shell, all under
//! `HKEY_CURRENT_USER` (no administrator rights):
//!
//! * `Software\Classes\MyEdit.Document`: the ProgID files open with;
//! * `Software\Classes\Applications\myedit.exe`: "Abrir con" entry and its
//!   supported types (also what lets the jump list show recent files);
//! * `Software\Classes\.<ext>\OpenWithProgids\MyEdit.Document` for each
//!   associated extension; optionally the extension's default value (the
//!   previous one is kept and restored when the association is removed);
//! * `Software\Classes\*\shell\MyEdit`: "Abrir con My Edit" in the context
//!   menu of every file;
//! * `Software\Classes\myedit`: the `myedit://` URI scheme;
//! * `Software\Microsoft\Windows\CurrentVersion\Uninstall\MyEdit`: the
//!   entry of "Aplicaciones instaladas" (written by the installer);
//! * `Software\MyEdit\Associations\<ext>`: which extensions we associated.
//!
//! Every path is relative to a [`Roots`], so tests work under
//! `HKCU\Software\MyEditTest\…` and never touch the real associations.

use std::io;
use std::path::{Path, PathBuf};

use crate::reg;

pub const PROG_ID: &str = "MyEdit.Document";
const APP_KEY: &str = r"Applications\myedit.exe";

/// Extensions offered by the installer and "Asociar extensiones…".
pub const KNOWN_EXTS: &[&str] = &[
    "txt",
    "log",
    "csv",
    "tsv",
    "json",
    "jsonl",
    "ndjson",
    "xml",
    "md",
    "ini",
    "cfg",
    "conf",
    "yaml",
    "yml",
    "toml",
    "sql",
    "html",
    "htm",
    "css",
    "js",
    "ts",
    "py",
    "rs",
    "c",
    "h",
    "cpp",
    "hpp",
    "cs",
    "java",
    "go",
    "sh",
    "ps1",
    "bat",
    "cmd",
    "reg",
    "properties",
    "env",
    "diff",
    "patch",
];

/// Extensions selected by default in the installer.
pub const DEFAULT_EXTS: &[&str] = &[
    "txt", "log", "csv", "tsv", "json", "jsonl", "ndjson", "md", "ini", "yaml", "yml",
];

/// Where the keys live.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Roots {
    pub classes: String,
    pub uninstall: String,
    pub app: String,
    /// Tell Explorer about changed associations (off in tests).
    pub notify: bool,
}

impl Roots {
    /// The real per-user locations.
    pub fn user() -> Roots {
        Roots {
            classes: r"Software\Classes".into(),
            uninstall: r"Software\Microsoft\Windows\CurrentVersion\Uninstall\MyEdit".into(),
            app: r"Software\MyEdit".into(),
            notify: true,
        }
    }

    /// Test locations under `HKCU\Software\MyEditTest\<name>`.
    pub fn test(name: &str) -> Roots {
        let base = format!(r"Software\MyEditTest\{name}");
        Roots {
            classes: format!(r"{base}\Classes"),
            uninstall: format!(r"{base}\Uninstall\MyEdit"),
            app: format!(r"{base}\MyEdit"),
            notify: false,
        }
    }

    /// [`Roots::test`] for a key given on a command line or in an
    /// environment variable: only `Software\MyEditTest\…` is accepted.
    pub fn test_from(key: &str) -> Option<Roots> {
        let k = key.trim().trim_matches('\\');
        let rest = k
            .strip_prefix(r"Software\MyEditTest\")
            .or_else(|| k.strip_prefix(r"HKCU\Software\MyEditTest\"))?;
        (!rest.is_empty() && !rest.contains("..")).then(|| Roots::test(rest))
    }

    fn cls(&self, sub: &str) -> String {
        format!(r"{}\{sub}", self.classes)
    }

    fn assoc_key(&self, ext: &str) -> String {
        format!(r"{}\Associations\{ext}", self.app)
    }
}

/// `txt`, `.TXT` -> `txt`; `None` for something that is not an extension.
pub fn normalize_ext(ext: &str) -> Option<String> {
    let e = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    (!e.is_empty()
        && e.len() <= 24
        && e.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-+".contains(&b)))
    .then_some(e)
}

fn command(exe: &Path) -> String {
    format!("\"{}\" \"%1\"", exe.display())
}

fn icon(exe: &Path) -> String {
    format!("\"{}\",0", exe.display())
}

/// The ProgID and the `Applications\myedit.exe` entry.
pub fn register_app(r: &Roots, exe: &Path) -> io::Result<()> {
    let p = r.cls(PROG_ID);
    reg::set_str(&p, None, "Documento de texto (My Edit)")?;
    reg::set_str(&p, Some("FriendlyTypeName"), "Documento de texto (My Edit)")?;
    reg::set_str(&format!(r"{p}\DefaultIcon"), None, &icon(exe))?;
    reg::set_str(&format!(r"{p}\shell\open\command"), None, &command(exe))?;
    let a = r.cls(APP_KEY);
    reg::set_str(&a, Some("FriendlyAppName"), "My Edit")?;
    reg::set_str(&format!(r"{a}\DefaultIcon"), None, &icon(exe))?;
    reg::set_str(&format!(r"{a}\shell\open\command"), None, &command(exe))?;
    for e in KNOWN_EXTS {
        reg::set_str(&format!(r"{a}\SupportedTypes"), Some(&format!(".{e}")), "")?;
    }
    reg::set_str(&r.app, Some("Exe"), &exe.to_string_lossy())?;
    Ok(())
}

/// The exe the registration points to, if any.
pub fn registered_exe(r: &Roots) -> Option<PathBuf> {
    reg::get_str(&r.app, Some("Exe")).map(PathBuf::from)
}

/// State of one extension.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtState {
    pub ext: String,
    /// In "Abrir con" (OpenWithProgids).
    pub associated: bool,
    /// The extension's default value is our ProgID.
    pub default: bool,
}

pub fn ext_state(r: &Roots, ext: &str) -> ExtState {
    let e = normalize_ext(ext).unwrap_or_else(|| ext.to_string());
    let key = r.cls(&format!(".{e}"));
    let associated = reg::value_names(&format!(r"{key}\OpenWithProgids"))
        .iter()
        .any(|n| n.eq_ignore_ascii_case(PROG_ID));
    let default = reg::get_str(&key, None).is_some_and(|v| v.eq_ignore_ascii_case(PROG_ID));
    ExtState {
        ext: e,
        associated,
        default,
    }
}

/// Extensions we associated (from our own bookkeeping).
pub fn associated_exts(r: &Roots) -> Vec<String> {
    let mut v = reg::subkeys(&format!(r"{}\Associations", r.app));
    v.sort();
    v
}

/// Associates `ext` with My Edit; with `make_default`, also as the
/// extension's default program (Windows may still prefer a program the
/// user chose explicitly before).
pub fn associate(r: &Roots, exe: &Path, ext: &str, make_default: bool) -> io::Result<()> {
    let e = normalize_ext(ext).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("extensión no válida: «{ext}»"),
        )
    })?;
    register_app(r, exe)?;
    let key = r.cls(&format!(".{e}"));
    reg::set_str(&format!(r"{key}\OpenWithProgids"), Some(PROG_ID), "")?;
    let book = r.assoc_key(&e);
    reg::set_dword(&book, "Default", u32::from(make_default))?;
    if make_default {
        let prev = reg::get_str(&key, None);
        if prev
            .as_deref()
            .is_none_or(|p| !p.eq_ignore_ascii_case(PROG_ID))
        {
            match prev {
                Some(p) => reg::set_str(&book, Some("Previous"), &p)?,
                None => reg::delete_value(&book, Some("Previous"))?,
            }
            reg::set_str(&key, None, PROG_ID)?;
        }
    } else if reg::get_str(&key, None).is_some_and(|v| v.eq_ignore_ascii_case(PROG_ID)) {
        restore_default(r, &e)?;
    }
    Ok(())
}

fn restore_default(r: &Roots, e: &str) -> io::Result<()> {
    let key = r.cls(&format!(".{e}"));
    match reg::get_str(&r.assoc_key(e), Some("Previous")) {
        Some(p) if !p.is_empty() => reg::set_str(&key, None, &p),
        _ => reg::delete_value(&key, None),
    }
}

/// Removes the association of `ext` (restoring the previous default).
pub fn unassociate(r: &Roots, ext: &str) -> io::Result<()> {
    let Some(e) = normalize_ext(ext) else {
        return Ok(());
    };
    let key = r.cls(&format!(".{e}"));
    reg::delete_value(&format!(r"{key}\OpenWithProgids"), Some(PROG_ID))?;
    if reg::get_str(&key, None).is_some_and(|v| v.eq_ignore_ascii_case(PROG_ID)) {
        restore_default(r, &e)?;
    }
    reg::delete_if_empty(&format!(r"{key}\OpenWithProgids"))?;
    reg::delete_if_empty(&key)?;
    reg::delete_tree(&r.assoc_key(&e))?;
    reg::delete_if_empty(&format!(r"{}\Associations", r.app))?;
    Ok(())
}

const MENU_KEY: &str = r"*\shell\MyEdit";

/// "Abrir con My Edit" in the context menu of every file.
pub fn set_context_menu(r: &Roots, exe: &Path, on: bool) -> io::Result<()> {
    let k = r.cls(MENU_KEY);
    if on {
        reg::set_str(&k, None, "Abrir con My Edit")?;
        reg::set_str(&k, Some("Icon"), &icon(exe))?;
        reg::set_str(&format!(r"{k}\command"), None, &command(exe))
    } else {
        reg::delete_tree(&k)?;
        reg::delete_if_empty(&r.cls(r"*\shell"))?;
        reg::delete_if_empty(&r.cls("*"))
    }
}

pub fn context_menu(r: &Roots) -> bool {
    reg::exists(&r.cls(MENU_KEY))
}

/// The `myedit://` scheme.
pub fn set_uri_scheme(r: &Roots, exe: &Path, on: bool) -> io::Result<()> {
    let k = r.cls("myedit");
    if on {
        reg::set_str(&k, None, "URL:My Edit")?;
        reg::set_str(&k, Some("URL Protocol"), "")?;
        reg::set_str(&format!(r"{k}\DefaultIcon"), None, &icon(exe))?;
        reg::set_str(&format!(r"{k}\shell\open\command"), None, &command(exe))
    } else {
        reg::delete_tree(&k)
    }
}

pub fn uri_scheme(r: &Roots) -> bool {
    reg::get_str(&r.cls("myedit"), Some("URL Protocol")).is_some()
}

/// The entry of "Aplicaciones instaladas".
#[derive(Clone, Debug)]
pub struct Uninstall<'a> {
    pub dir: &'a Path,
    pub exe: &'a Path,
    pub uninstaller: &'a Path,
    pub version: &'a str,
    pub size_kb: u32,
}

pub fn write_uninstall(r: &Roots, u: &Uninstall) -> io::Result<()> {
    let k = &r.uninstall;
    reg::set_str(k, Some("DisplayName"), "My Edit")?;
    reg::set_str(k, Some("DisplayVersion"), u.version)?;
    reg::set_str(k, Some("Publisher"), "My Edit")?;
    reg::set_str(k, Some("DisplayIcon"), &format!("{},0", u.exe.display()))?;
    reg::set_str(k, Some("InstallLocation"), &u.dir.to_string_lossy())?;
    reg::set_str(
        k,
        Some("UninstallString"),
        &format!("\"{}\" --uninstall", u.uninstaller.display()),
    )?;
    reg::set_str(
        k,
        Some("QuietUninstallString"),
        &format!("\"{}\" --uninstall --silent", u.uninstaller.display()),
    )?;
    reg::set_str(
        k,
        Some("URLInfoAbout"),
        "https://github.com/termal73/myedit",
    )?;
    reg::set_dword(k, "NoModify", 1)?;
    reg::set_dword(k, "NoRepair", 1)?;
    reg::set_dword(k, "EstimatedSize", u.size_kb)?;
    Ok(())
}

/// Installation folder recorded by the installer.
pub fn install_location(r: &Roots) -> Option<PathBuf> {
    reg::get_str(&r.uninstall, Some("InstallLocation")).map(PathBuf::from)
}

pub fn installed_version(r: &Roots) -> Option<String> {
    reg::get_str(&r.uninstall, Some("DisplayVersion"))
}

/// After a self-update: refreshes `DisplayVersion` when `exe` is the
/// installed copy. Returns whether it changed anything.
pub fn refresh_version(r: &Roots, exe: &Path, version: &str) -> bool {
    let Some(dir) = install_location(r) else {
        return false;
    };
    let same = exe.parent().is_some_and(|p| {
        p.to_string_lossy()
            .eq_ignore_ascii_case(&dir.to_string_lossy())
    });
    if !same || installed_version(r).as_deref() == Some(version) {
        return false;
    }
    reg::set_str(&r.uninstall, Some("DisplayVersion"), version).is_ok()
}

/// Removes everything registered by My Edit.
pub fn remove_all(r: &Roots) -> io::Result<()> {
    for e in associated_exts(r) {
        unassociate(r, &e)?;
    }
    set_context_menu(r, Path::new(""), false)?;
    set_uri_scheme(r, Path::new(""), false)?;
    reg::delete_tree(&r.cls(PROG_ID))?;
    reg::delete_tree(&r.cls(APP_KEY))?;
    reg::delete_if_empty(&r.cls("Applications"))?;
    reg::delete_tree(&r.uninstall)?;
    reg::delete_tree(&r.app)?;
    if !r.notify {
        // Test roots: the whole Software\MyEditTest\<name> key is ours.
        if let Some(base) = r.classes.strip_suffix(r"\Classes") {
            reg::delete_tree(base)?;
        }
    }
    Ok(())
}

/// Tells Explorer that associations changed (icons, "Abrir con").
pub fn notify(r: &Roots) {
    if r.notify {
        use windows_sys::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};
        // SAFETY: no pointers.
        unsafe {
            SHChangeNotify(
                SHCNE_ASSOCCHANGED as i32,
                SHCNF_IDLIST,
                std::ptr::null(),
                std::ptr::null(),
            )
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test root that is deleted on drop (also when an assert fails).
    struct TestRoot(Roots, String);

    impl TestRoot {
        fn new(name: &str) -> TestRoot {
            let name = format!("{name}-{}", std::process::id());
            let _ = reg::delete_tree(&format!(r"Software\MyEditTest\{name}"));
            TestRoot(Roots::test(&name), name)
        }
    }

    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = reg::delete_tree(&format!(r"Software\MyEditTest\{}", self.1));
            let _ = reg::delete_if_empty(r"Software\MyEditTest");
        }
    }

    #[test]
    fn extensions_are_normalized() {
        assert_eq!(normalize_ext(".TXT").as_deref(), Some("txt"));
        assert_eq!(normalize_ext(" log ").as_deref(), Some("log"));
        assert_eq!(normalize_ext("c++").as_deref(), Some("c++"));
        assert_eq!(normalize_ext(""), None);
        assert_eq!(normalize_ext("a\\b"), None);
        assert_eq!(normalize_ext("txt;del"), None);
        for e in KNOWN_EXTS.iter().chain(DEFAULT_EXTS) {
            assert_eq!(normalize_ext(e).as_deref(), Some(*e));
        }
        for e in DEFAULT_EXTS {
            assert!(KNOWN_EXTS.contains(e), "{e}");
        }
    }

    #[test]
    fn test_roots_only_under_the_test_key() {
        assert!(Roots::test_from(r"Software\MyEditTest\e2e").is_some());
        assert!(Roots::test_from(r"HKCU\Software\MyEditTest\x\y").is_some());
        assert!(Roots::test_from(r"Software\Classes").is_none());
        assert!(Roots::test_from(r"Software\MyEditTest\").is_none());
        assert!(Roots::test_from(r"Software\MyEditTest\..\Classes").is_none());
    }

    #[test]
    fn associate_and_restore_the_previous_default() {
        let t = TestRoot::new("assoc");
        let r = &t.0;
        let exe = Path::new(r"C:\Programas\My Edit\myedit.exe");
        // Another program owned .log before.
        reg::set_str(&r.cls(".log"), None, "OtroEditor.log").unwrap();
        associate(r, exe, ".log", true).unwrap();
        associate(r, exe, "TXT", false).unwrap();
        assert_eq!(
            ext_state(r, "log"),
            ExtState {
                ext: "log".into(),
                associated: true,
                default: true
            }
        );
        let txt = ext_state(r, "txt");
        assert!(txt.associated && !txt.default);
        assert_eq!(associated_exts(r), ["log", "txt"]);
        assert_eq!(
            reg::get_str(&r.cls(r"MyEdit.Document\shell\open\command"), None).as_deref(),
            Some(r#""C:\Programas\My Edit\myedit.exe" "%1""#)
        );
        assert_eq!(registered_exe(r).as_deref(), Some(exe));
        // Re-associating as default does not lose the saved previous value.
        associate(r, exe, "log", true).unwrap();
        unassociate(r, "log").unwrap();
        assert_eq!(
            reg::get_str(&r.cls(".log"), None).as_deref(),
            Some("OtroEditor.log")
        );
        assert!(!ext_state(r, "log").associated);
        unassociate(r, "txt").unwrap();
        assert!(!reg::exists(&r.cls(".txt")), "empty keys are removed");
        assert!(associated_exts(r).is_empty());
    }

    #[test]
    fn default_off_restores_the_previous_value() {
        let t = TestRoot::new("assoc-off");
        let r = &t.0;
        let exe = Path::new(r"C:\x\myedit.exe");
        associate(r, exe, "md", true).unwrap();
        assert!(ext_state(r, "md").default);
        associate(r, exe, "md", false).unwrap();
        let s = ext_state(r, "md");
        assert!(s.associated && !s.default);
        assert_eq!(reg::get_str(&r.cls(".md"), None), None);
    }

    #[test]
    fn context_menu_uri_and_uninstall_entry() {
        let t = TestRoot::new("menu");
        let r = &t.0;
        let dir = Path::new(r"C:\Users\u\AppData\Local\Programs\MyEdit");
        let exe = dir.join("myedit.exe");
        set_context_menu(r, &exe, true).unwrap();
        set_uri_scheme(r, &exe, true).unwrap();
        assert!(context_menu(r) && uri_scheme(r));
        assert_eq!(
            reg::get_str(&r.cls(r"myedit\shell\open\command"), None).as_deref(),
            Some(r#""C:\Users\u\AppData\Local\Programs\MyEdit\myedit.exe" "%1""#)
        );
        write_uninstall(
            r,
            &Uninstall {
                dir,
                exe: &exe,
                uninstaller: &dir.join("uninstall.exe"),
                version: "0.4.0",
                size_kb: 1234,
            },
        )
        .unwrap();
        assert_eq!(install_location(r).as_deref(), Some(dir));
        assert_eq!(reg::get_dword(&r.uninstall, "EstimatedSize"), Some(1234));
        assert!(refresh_version(r, &exe, "0.5.0"));
        assert_eq!(installed_version(r).as_deref(), Some("0.5.0"));
        assert!(!refresh_version(r, &exe, "0.5.0"));
        assert!(!refresh_version(
            r,
            Path::new(r"C:\otro\myedit.exe"),
            "0.6.0"
        ));
        associate(r, &exe, "csv", true).unwrap();
        remove_all(r).unwrap();
        assert!(!context_menu(r) && !uri_scheme(r));
        assert!(install_location(r).is_none());
        assert!(!ext_state(r, "csv").associated);
        assert!(
            reg::subkeys(&r.classes).is_empty(),
            "{:?}",
            reg::subkeys(&r.classes)
        );
    }
}
