//! Per-user installer and uninstaller of My Edit for Windows (no
//! administrator rights).
//!
//! ```text
//! MyEdit-Setup-<v>.exe                      asistente gráfico
//! MyEdit-Setup-<v>.exe --silent [opciones]  sin ventanas
//!   --dir <carpeta>        (por defecto %LOCALAPPDATA%\Programs\MyEdit)
//!   --ext txt,log,...      extensiones a asociar (sin --ext se conservan)
//!   --default              My Edit como programa predeterminado de ellas
//!   --context-menu         «Abrir con My Edit» en el menú contextual
//!   --uri                  enlaces myedit://
//!   --desktop              acceso directo en el escritorio
//!   --no-start-menu        sin acceso en el menú Inicio
//! uninstall.exe --uninstall [--silent] [--remove-settings]
//! myedit-setup --pack <myedit.exe> <salida.exe> [--version <v>]
//! ```
//!
//! For tests only: `--reg-root Software\MyEditTest\<nombre>`,
//! `--start-menu-dir <carpeta>` and `--desktop-dir <carpeta>` redirect
//! the registry keys and the shortcuts.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod install;

#[cfg(windows)]
mod gui;

use std::path::PathBuf;

#[derive(Debug, Default)]
pub struct Args {
    pub silent: bool,
    pub uninstall: bool,
    pub remove_settings: bool,
    pub dir: Option<PathBuf>,
    pub exts: Option<Vec<String>>,
    pub make_default: bool,
    pub context_menu: bool,
    pub uri: bool,
    pub desktop: bool,
    pub no_start_menu: bool,
    pub reg_root: Option<String>,
    pub start_menu_dir: Option<PathBuf>,
    pub desktop_dir: Option<PathBuf>,
    pub pack: Option<(PathBuf, PathBuf)>,
    pub version: Option<String>,
    pub help: bool,
}

pub fn parse_args(mut it: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut a = Args::default();
    while let Some(x) = it.next() {
        let mut val = |name: &str| it.next().ok_or_else(|| format!("falta el valor de {name}"));
        match x.to_ascii_lowercase().as_str() {
            "--silent" | "/s" | "-s" | "/silent" => a.silent = true,
            "--uninstall" | "/uninstall" => a.uninstall = true,
            "--remove-settings" => a.remove_settings = true,
            "--dir" => a.dir = Some(val("--dir")?.into()),
            "--ext" => {
                a.exts = Some(
                    val("--ext")?
                        .split([',', ';', ' '])
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect(),
                )
            }
            "--default" => a.make_default = true,
            "--context-menu" => a.context_menu = true,
            "--uri" => a.uri = true,
            "--desktop" => a.desktop = true,
            "--no-start-menu" => a.no_start_menu = true,
            "--reg-root" => a.reg_root = Some(val("--reg-root")?),
            "--start-menu-dir" => a.start_menu_dir = Some(val("--start-menu-dir")?.into()),
            "--desktop-dir" => a.desktop_dir = Some(val("--desktop-dir")?.into()),
            "--version" => a.version = Some(val("--version")?),
            "--pack" => {
                let exe = val("--pack")?;
                let out = val("--pack")?;
                a.pack = Some((exe.into(), out.into()));
            }
            "--help" | "-h" | "/?" => a.help = true,
            _ => return Err(format!("opción desconocida «{x}»")),
        }
    }
    Ok(a)
}

/// Version printed by `myedit.exe --version` ("My Edit 0.5.0").
fn exe_version(exe: &std::path::Path) -> Result<String, String> {
    let out = std::process::Command::new(exe)
        .arg("--version")
        .output()
        .map_err(|e| format!("no se pudo ejecutar {}: {e}", exe.display()))?;
    let s = String::from_utf8_lossy(&out.stdout);
    s.trim()
        .strip_prefix("My Edit ")
        .map(str::to_string)
        .ok_or_else(|| {
            format!(
                "{} --version no devolvió la versión: «{}»",
                exe.display(),
                s.trim()
            )
        })
}

fn pack(
    exe: &std::path::Path,
    out: &std::path::Path,
    version: Option<String>,
) -> Result<(), String> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let me = std::fs::read(&me).map_err(|e| e.to_string())?;
    let stub_len = install::payload(&me)?.map_or(me.len(), |p| p.stub_len);
    let version = match version {
        Some(v) => v,
        None => exe_version(exe)?,
    };
    let bytes = std::fs::read(exe).map_err(|e| format!("{}: {e}", exe.display()))?;
    std::fs::write(out, install::pack(&me[..stub_len], &bytes, &version))
        .map_err(|e| format!("{}: {e}", out.display()))?;
    println!("{} (My Edit {version})", out.display());
    Ok(())
}

#[cfg(windows)]
pub fn options(a: &Args) -> Result<install::Options, String> {
    let roots = match &a.reg_root {
        Some(k) => myedit_shell::assoc::Roots::test_from(k)
            .ok_or("--reg-root solo admite Software\\MyEditTest\\<nombre>")?,
        None => myedit_shell::assoc::Roots::user(),
    };
    let dir = match &a.dir {
        Some(d) => std::path::absolute(d).map_err(|e| format!("{}: {e}", d.display()))?,
        // The uninstaller removes the copy it belongs to.
        None if a.uninstall && install::own_dir().is_some() => {
            install::own_dir().unwrap_or_default()
        }
        None => install::default_dir().ok_or("LOCALAPPDATA no está definido")?,
    };
    let start_menu = if a.no_start_menu {
        None
    } else {
        a.start_menu_dir
            .clone()
            .or_else(myedit_shell::folders::start_menu_programs)
    };
    let desktop = if a.desktop || a.uninstall {
        a.desktop_dir
            .clone()
            .or_else(myedit_shell::folders::desktop)
    } else {
        None
    };
    Ok(install::Options {
        dir,
        exts: a.exts.clone(),
        make_default: a.make_default,
        context_menu: a.context_menu,
        uri_scheme: a.uri,
        start_menu,
        desktop,
        roots,
    })
}

/// `%APPDATA%\MyEdit` and `%LOCALAPPDATA%\MyEdit` (settings, sessions,
/// downloaded updates).
pub fn config_dirs() -> Vec<PathBuf> {
    ["APPDATA", "LOCALAPPDATA"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|d| PathBuf::from(d).join("MyEdit"))
        .collect()
}

#[cfg(windows)]
fn silent(a: &Args) -> Result<String, String> {
    let opts = options(a)?;
    let me_path = std::env::current_exe().map_err(|e| e.to_string())?;
    if a.uninstall {
        let left = install::uninstall(&opts, Some(&me_path), a.remove_settings, &config_dirs())?;
        if let Some(f) = left.self_delete {
            install::schedule_self_delete(&f);
        }
        return Ok("My Edit desinstalado".into());
    }
    let me = std::fs::read(&me_path).map_err(|e| e.to_string())?;
    let p = install::payload(&me)?
        .ok_or("este programa no lleva My Edit dentro (usa --uninstall o --pack)")?;
    let stub = &me[..p.stub_len];
    install::install(&opts, &p, stub)
}

fn print(s: &str) {
    #[cfg(windows)]
    // SAFETY: plain Win32 call.
    unsafe {
        windows_sys::Win32::System::Console::AttachConsole(u32::MAX);
    }
    println!("{s}");
}

const HELP: &str = "Instalador de My Edit (por usuario, sin permisos de administrador)

  MyEdit-Setup.exe [--silent] [--dir carpeta] [--ext txt,log] [--default]
                   [--context-menu] [--uri] [--desktop] [--no-start-menu]
  uninstall.exe --uninstall [--silent] [--remove-settings]
  myedit-setup --pack myedit.exe MyEdit-Setup.exe [--version v]";

fn main() {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(e) => {
            print(&format!("Error: {e}\n\n{HELP}"));
            std::process::exit(2);
        }
    };
    if args.help {
        print(HELP);
        return;
    }
    if let Some((exe, out)) = &args.pack {
        if let Err(e) = pack(exe, out, args.version.clone()) {
            print(&format!("Error: {e}"));
            std::process::exit(1);
        }
        return;
    }
    #[cfg(windows)]
    {
        if args.silent {
            match silent(&args) {
                Ok(m) => print(&m),
                Err(e) => {
                    print(&format!("Error: {e}"));
                    std::process::exit(1);
                }
            }
            return;
        }
        if let Err(e) = gui::run(args) {
            print(&format!("Error: {e}"));
            std::process::exit(1);
        }
    }
    #[cfg(not(windows))]
    {
        print("El instalador es solo para Windows; en Linux usa la AppImage.");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &[&str]) -> Result<Args, String> {
        parse_args(s.iter().map(|x| x.to_string()))
    }

    #[test]
    fn arguments() {
        let a = args(&["/S", "--ext", "txt,.log json", "--default", "--uri"]).unwrap();
        assert!(a.silent && a.make_default && a.uri && !a.context_menu);
        assert_eq!(a.exts.unwrap(), ["txt", ".log", "json"]);
        let a = args(&["--uninstall", "--remove-settings"]).unwrap();
        assert!(a.uninstall && a.remove_settings && a.exts.is_none());
        assert!(args(&["--dir"]).is_err());
        assert!(args(&["--borrar-todo"]).is_err());
        let a = args(&["--pack", "a.exe", "b.exe"]).unwrap();
        assert_eq!(a.pack.unwrap().1, PathBuf::from("b.exe"));
    }

    #[cfg(windows)]
    #[test]
    fn real_keys_unless_a_test_root_is_given() {
        let a = args(&["--reg-root", r"Software\MyEditTest\x"]).unwrap();
        assert!(!options(&a).unwrap().roots.notify);
        let a = args(&["--reg-root", r"Software\Classes"]).unwrap();
        assert!(options(&a).is_err());
        assert!(options(&args(&[]).unwrap()).unwrap().roots.notify);
    }
}
