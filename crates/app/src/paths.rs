//! Per-user directories on Linux and other Unix systems (XDG Base Directory
//! specification); Windows uses `%APPDATA%` / `%LOCALAPPDATA%` directly.

use std::ffi::OsString;
use std::path::PathBuf;

/// `$XDG_CONFIG_HOME/myedit`, by default `~/.config/myedit`.
/// (Unit tests use their own folder, see `crate::session::test_root`.)
#[cfg_attr(test, allow(dead_code))]
pub fn config_dir() -> Option<PathBuf> {
    xdg_dir(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
        ".config",
    )
}

/// The XDG variable when set to an absolute path (relative values are
/// invalid per the spec and ignored), else `$HOME/<fallback>`.
fn xdg_dir(var: Option<OsString>, home: Option<OsString>, fallback: &str) -> Option<PathBuf> {
    var.map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            home.filter(|h| !h.is_empty())
                .map(|h| PathBuf::from(h).join(fallback))
        })
        .map(|d| d.join("myedit"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xdg_rules() {
        let os = |s: &str| Some(OsString::from(s));
        assert_eq!(
            xdg_dir(os("/x/cfg"), os("/home/u"), ".config"),
            Some(PathBuf::from("/x/cfg/myedit"))
        );
        assert_eq!(
            xdg_dir(None, os("/home/u"), ".config"),
            Some(PathBuf::from("/home/u/.config/myedit"))
        );
        assert_eq!(
            xdg_dir(os("relative"), os("/home/u"), ".config"),
            Some(PathBuf::from("/home/u/.config/myedit")),
            "relative XDG paths are ignored"
        );
        assert_eq!(xdg_dir(None, None, ".config"), None);
        assert_eq!(xdg_dir(None, os(""), ".config"), None);
    }
}
