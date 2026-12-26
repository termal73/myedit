//! What the installer does: the packed payload, installing, uninstalling.
//!
//! The installer is one exe: the setup program itself followed by the
//! payload (`myedit.exe`), its version, its SHA-256, its length and a
//! magic tail. `myedit-setup --pack <myedit.exe> <salida.exe>` writes it.
//! The uninstaller is the same program without the payload, copied to
//! `<carpeta>\uninstall.exe`.
//!
//! Everything is per user: the program goes to
//! `%LOCALAPPDATA%\Programs\MyEdit` (where My Edit 0.1.0 was installed by
//! hand and where the self-updater replaces `myedit.exe` in place), the
//! shortcuts to the user's Start menu and desktop, the registry keys to
//! `HKEY_CURRENT_USER`.

// Only `--pack` is used outside Windows.
#![cfg_attr(not(windows), allow(dead_code))]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

const MAGIC: &[u8; 8] = b"MYEDPAY1";
/// sha256 (32) + version length (4) + payload length (8) + magic (8).
const TAIL: usize = 32 + 4 + 8 + 8;

pub const EXE_NAME: &str = "myedit.exe";
pub const UNINSTALLER: &str = "uninstall.exe";
pub const SHORTCUT: &str = "My Edit.lnk";

/// A packed payload found at the end of the installer.
pub struct Payload<'a> {
    pub exe: &'a [u8],
    pub version: String,
    /// Length of the setup program alone (the uninstaller).
    pub stub_len: usize,
}

/// Appends `exe` (version `version`) to `stub`.
pub fn pack(stub: &[u8], exe: &[u8], version: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(stub.len() + exe.len() + TAIL + version.len());
    out.extend_from_slice(stub);
    out.extend_from_slice(exe);
    out.extend_from_slice(version.as_bytes());
    out.extend_from_slice(&Sha256::digest(exe));
    out.extend_from_slice(&(version.len() as u32).to_le_bytes());
    out.extend_from_slice(&(exe.len() as u64).to_le_bytes());
    out.extend_from_slice(MAGIC);
    out
}

/// The payload of a packed installer; `Ok(None)` when there is none (the
/// uninstaller). A damaged payload is an error.
pub fn payload(me: &[u8]) -> Result<Option<Payload<'_>>, String> {
    if me.len() < TAIL || &me[me.len() - 8..] != MAGIC {
        return Ok(None);
    }
    let n = me.len();
    let exe_len = u64::from_le_bytes(me[n - 16..n - 8].try_into().unwrap()) as usize;
    let ver_len = u32::from_le_bytes(me[n - 20..n - 16].try_into().unwrap()) as usize;
    let sha = &me[n - 52..n - 20];
    let body = n - TAIL;
    if ver_len > 64 || exe_len.checked_add(ver_len).is_none_or(|t| t > body) {
        return Err("el instalador está dañado (longitudes no válidas)".into());
    }
    let ver_at = body - ver_len;
    let exe_at = ver_at - exe_len;
    let exe = &me[exe_at..ver_at];
    if Sha256::digest(exe).as_slice() != sha {
        return Err(
            "el instalador está dañado (la suma SHA-256 no coincide); vuelve a descargarlo".into(),
        );
    }
    let version = String::from_utf8(me[ver_at..body].to_vec())
        .map_err(|_| "el instalador está dañado (versión)".to_string())?;
    Ok(Some(Payload {
        exe,
        version,
        stub_len: exe_at,
    }))
}

/// The default installation folder.
pub fn default_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Programs").join("MyEdit"))
}

/// Install / uninstall options.
#[derive(Clone, Debug)]
pub struct Options {
    pub dir: PathBuf,
    /// Extensions to associate (`None`: keep the current associations).
    pub exts: Option<Vec<String>>,
    pub make_default: bool,
    pub context_menu: bool,
    pub uri_scheme: bool,
    pub start_menu: Option<PathBuf>,
    pub desktop: Option<PathBuf>,
    #[cfg(windows)]
    pub roots: myedit_shell::assoc::Roots,
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("exe.new");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// Puts the new `myedit.exe` in place. A running copy cannot be replaced
/// but can be renamed: it becomes `myedit.exe.old`, which the new version
/// deletes once it has run fine (the self-updater's own mechanism).
fn place_exe(exe: &Path, bytes: &[u8]) -> io::Result<()> {
    if exe.exists() && fs::remove_file(exe).is_err() {
        let mut old = exe.as_os_str().to_owned();
        old.push(".old");
        let old = PathBuf::from(old);
        let _ = fs::remove_file(&old);
        fs::rename(exe, &old).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!(
                    "no se puede reemplazar {} (¿está abierto?): {e}",
                    exe.display()
                ),
            )
        })?;
    }
    write_atomic(exe, bytes)
}

fn shortcut(exe: &Path, dir: &Path) -> myedit_shell::lnk::Shortcut {
    myedit_shell::lnk::Shortcut {
        target: exe.to_path_buf(),
        description: "Editor de texto para archivos enormes".into(),
        working_dir: Some(dir.to_path_buf()),
        arguments: String::new(),
        icon: Some((exe.to_path_buf(), 0)),
        id_list: myedit_shell::lnk::id_list(exe),
    }
}

/// Whether the `.lnk` at `link` points to `exe`.
fn is_our_shortcut(link: &Path, exe: &Path) -> bool {
    fs::read(link)
        .ok()
        .and_then(|b| myedit_shell::lnk::read_target(&b))
        .is_some_and(|t| {
            t.to_string_lossy()
                .eq_ignore_ascii_case(&exe.to_string_lossy())
        })
}

fn dir_size_kb(dir: &Path) -> u32 {
    let bytes: u64 = fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.metadata().ok())
                .filter(|m| m.is_file())
                .map(|m| m.len())
                .sum()
        })
        .unwrap_or(0);
    (bytes / 1024).min(u32::MAX as u64) as u32
}

/// Installs `payload` with `opts`; `stub` is the setup program alone
/// (copied as the uninstaller). Returns a summary for the user.
pub fn install(opts: &Options, payload: &Payload, stub: &[u8]) -> Result<String, String> {
    let e = |what: &str, err: io::Error| format!("{what}: {err}");
    fs::create_dir_all(&opts.dir).map_err(|x| e("No se pudo crear la carpeta", x))?;
    let exe = opts.dir.join(EXE_NAME);
    place_exe(&exe, payload.exe).map_err(|x| e("No se pudo copiar My Edit", x))?;
    let uninst = opts.dir.join(UNINSTALLER);
    // An uninstaller that is running (very unlikely) keeps its old copy.
    if let Err(x) = write_atomic(&uninst, stub) {
        if !uninst.exists() {
            return Err(e("No se pudo crear el desinstalador", x));
        }
    }
    let mut notes = vec![format!(
        "My Edit {} instalado en {}",
        payload.version,
        opts.dir.display()
    )];
    if let Some(sm) = &opts.start_menu {
        myedit_shell::lnk::write(&sm.join(SHORTCUT), &shortcut(&exe, &opts.dir))
            .map_err(|x| e("No se pudo crear el acceso del menú Inicio", x))?;
        notes.push("Acceso directo en el menú Inicio".into());
    }
    if let Some(d) = &opts.desktop {
        myedit_shell::lnk::write(&d.join(SHORTCUT), &shortcut(&exe, &opts.dir))
            .map_err(|x| e("No se pudo crear el acceso del escritorio", x))?;
        notes.push("Acceso directo en el escritorio".into());
    }
    #[cfg(windows)]
    {
        use myedit_shell::assoc;
        let r = &opts.roots;
        let reg = |what: &str, res: io::Result<()>| res.map_err(|x| e(what, x));
        reg("No se pudo registrar My Edit", assoc::register_app(r, &exe))?;
        if let Some(exts) = &opts.exts {
            let wanted: Vec<String> = exts
                .iter()
                .filter_map(|x| assoc::normalize_ext(x))
                .collect();
            for old in assoc::associated_exts(r) {
                if !wanted.contains(&old) {
                    reg(
                        "No se pudo quitar una asociación",
                        assoc::unassociate(r, &old),
                    )?;
                }
            }
            for x in &wanted {
                reg(
                    "No se pudo asociar una extensión",
                    assoc::associate(r, &exe, x, opts.make_default),
                )?;
            }
            if !wanted.is_empty() {
                notes.push(format!("Extensiones asociadas: {}", wanted.join(", ")));
            }
        }
        reg(
            "No se pudo cambiar el menú contextual",
            assoc::set_context_menu(r, &exe, opts.context_menu),
        )?;
        reg(
            "No se pudo registrar myedit://",
            assoc::set_uri_scheme(r, &exe, opts.uri_scheme),
        )?;
        reg(
            "No se pudo crear la entrada de desinstalación",
            assoc::write_uninstall(
                r,
                &assoc::Uninstall {
                    dir: &opts.dir,
                    exe: &exe,
                    uninstaller: &uninst,
                    version: &payload.version,
                    size_kb: dir_size_kb(&opts.dir),
                },
            ),
        )?;
        assoc::notify(r);
    }
    Ok(notes.join("\n"))
}

/// What [`uninstall`] left for the caller to do.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Leftover {
    /// The running uninstaller (delete it after exiting).
    pub self_delete: Option<PathBuf>,
}

/// Removes My Edit from `opts.dir`, its shortcuts (only those pointing to
/// it) and its registry keys. `me` is the running exe. With
/// `remove_config`, also `config_dirs`.
pub fn uninstall(
    opts: &Options,
    me: Option<&Path>,
    remove_config: bool,
    config_dirs: &[PathBuf],
) -> Result<Leftover, String> {
    let exe = opts.dir.join(EXE_NAME);
    if exe.exists() && fs::remove_file(&exe).is_err() {
        return Err("No se puede borrar myedit.exe: cierra My Edit y vuelve a intentarlo".into());
    }
    for name in [
        "myedit.exe.old",
        "myedit.exe.old.ok",
        "myedit.exe.new",
        "uninstall.exe.new",
    ] {
        let _ = fs::remove_file(opts.dir.join(name));
    }
    for d in [&opts.start_menu, &opts.desktop].into_iter().flatten() {
        let l = d.join(SHORTCUT);
        if is_our_shortcut(&l, &exe) {
            let _ = fs::remove_file(l);
        }
    }
    #[cfg(windows)]
    {
        myedit_shell::assoc::remove_all(&opts.roots)
            .map_err(|x| format!("No se pudieron borrar las claves del registro: {x}"))?;
        myedit_shell::assoc::notify(&opts.roots);
    }
    if remove_config {
        for d in config_dirs {
            let _ = fs::remove_dir_all(d);
        }
    }
    let uninst = opts.dir.join(UNINSTALLER);
    let mut left = Leftover::default();
    let running_here = me.is_some_and(|m| {
        m.to_string_lossy()
            .eq_ignore_ascii_case(&uninst.to_string_lossy())
    });
    if running_here {
        left.self_delete = Some(uninst);
    } else {
        let _ = fs::remove_file(&uninst);
        let _ = fs::remove_dir(&opts.dir);
    }
    Ok(left)
}

/// The folder of the running uninstaller (`None` when this is the setup).
pub fn own_dir() -> Option<PathBuf> {
    let me = std::env::current_exe().ok()?;
    me.file_name()?
        .eq_ignore_ascii_case(UNINSTALLER)
        .then(|| me.parent().map(Path::to_path_buf))?
}

/// `%SystemRoot%\System32` (never a program found in another folder).
#[cfg(windows)]
fn system32() -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("System32")
}

/// Deletes the running uninstaller and its folder (if empty) once this
/// process has exited: a hidden `cmd` waits two seconds and deletes them.
#[cfg(windows)]
pub fn schedule_self_delete(file: &Path) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let dir = file.parent().unwrap_or(Path::new("."));
    let sys = system32();
    let script = format!(
        "\"{}\" 127.0.0.1 -n 3 >nul & del /f /q \"{}\" & rmdir \"{}\"",
        sys.join("ping.exe").display(),
        file.display(),
        dir.display()
    );
    let _ = std::process::Command::new(sys.join("cmd.exe"))
        .arg("/d")
        .arg("/c")
        .raw_arg(&script)
        .current_dir(&sys)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_and_read_back() {
        let stub = b"MZ setup program".to_vec();
        let exe = vec![7u8; 5000];
        let packed = pack(&stub, &exe, "0.5.0");
        let p = payload(&packed).unwrap().unwrap();
        assert_eq!(p.exe, &exe[..]);
        assert_eq!(p.version, "0.5.0");
        assert_eq!(&packed[..p.stub_len], &stub[..]);
        assert!(
            payload(&stub).unwrap().is_none(),
            "the uninstaller has none"
        );
        let mut bad = packed.clone();
        bad[stub.len() + 10] ^= 1;
        assert!(payload(&bad).is_err());
        let mut short = packed.clone();
        let n = short.len();
        short[n - 16..n - 8].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(payload(&short).is_err());
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("myedit-setup-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[cfg(windows)]
    struct Key(String);
    #[cfg(windows)]
    impl Drop for Key {
        fn drop(&mut self) {
            let _ = myedit_shell::reg::delete_tree(&format!(r"Software\MyEditTest\{}", self.0));
            let _ = myedit_shell::reg::delete_if_empty(r"Software\MyEditTest");
        }
    }

    #[test]
    fn install_upgrade_and_uninstall() {
        let base = tmp("inst");
        #[cfg(windows)]
        let name = format!("setup-{}", std::process::id());
        #[cfg(windows)]
        let _key = Key(name.clone());
        let opts = Options {
            dir: base.join("Programs").join("MyEdit"),
            exts: Some(vec!["txt".into(), ".LOG".into()]),
            make_default: false,
            context_menu: true,
            uri_scheme: true,
            start_menu: Some(base.join("Start")),
            desktop: None,
            #[cfg(windows)]
            roots: myedit_shell::assoc::Roots::test(&name),
        };
        let stub = b"stub".to_vec();
        let packed = pack(&stub, b"exe v1", "0.5.0");
        let p = payload(&packed).unwrap().unwrap();
        let msg = install(&opts, &p, &stub).unwrap();
        assert!(msg.contains("0.5.0"), "{msg}");
        assert_eq!(fs::read(opts.dir.join(EXE_NAME)).unwrap(), b"exe v1");
        assert_eq!(fs::read(opts.dir.join(UNINSTALLER)).unwrap(), b"stub");
        let link = base.join("Start").join(SHORTCUT);
        assert!(is_our_shortcut(&link, &opts.dir.join(EXE_NAME)));
        #[cfg(windows)]
        {
            use myedit_shell::assoc;
            let r = &opts.roots;
            assert_eq!(assoc::associated_exts(r), ["log", "txt"]);
            assert!(assoc::context_menu(r) && assoc::uri_scheme(r));
            assert_eq!(assoc::installed_version(r).as_deref(), Some("0.5.0"));
        }
        // Upgrade over a "running" exe: here simply over the old file,
        // with fewer extensions and no context menu.
        let opts2 = Options {
            exts: Some(vec!["txt".into()]),
            context_menu: false,
            ..opts.clone()
        };
        let packed = pack(&stub, b"exe v2", "0.6.0");
        install(&opts2, &payload(&packed).unwrap().unwrap(), &stub).unwrap();
        assert_eq!(fs::read(opts.dir.join(EXE_NAME)).unwrap(), b"exe v2");
        #[cfg(windows)]
        {
            use myedit_shell::assoc;
            let r = &opts.roots;
            assert_eq!(assoc::associated_exts(r), ["txt"]);
            assert!(!assoc::context_menu(r));
        }
        // A shortcut that is not ours is left alone.
        let other = base.join("Desk");
        fs::create_dir_all(&other).unwrap();
        myedit_shell::lnk::write(
            &other.join(SHORTCUT),
            &myedit_shell::lnk::Shortcut {
                target: PathBuf::from(r"C:\Otro\myedit.exe"),
                ..Default::default()
            },
        )
        .unwrap();
        let cfg = base.join("config");
        fs::create_dir_all(&cfg).unwrap();
        let opts3 = Options {
            desktop: Some(other.clone()),
            ..opts2
        };
        let left = uninstall(&opts3, None, false, std::slice::from_ref(&cfg)).unwrap();
        assert_eq!(left, Leftover::default());
        assert!(!opts.dir.exists(), "folder removed");
        assert!(!link.exists());
        assert!(other.join(SHORTCUT).exists(), "foreign shortcut kept");
        assert!(cfg.exists(), "settings kept unless asked");
        #[cfg(windows)]
        assert!(myedit_shell::assoc::install_location(&opts.roots).is_none());
        let _ = fs::remove_dir_all(&base);
    }
}
