//! Linux: installing an update means replacing the AppImage file the app was
//! started from (`$APPIMAGE`, set by the AppImage runtime). The running
//! process keeps its own (already mounted) copy, so the file can be swapped
//! underneath it with a plain rename.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::{healthy_marker, old_path};

/// The AppImage this process runs from, when it is one.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn running_appimage() -> Option<PathBuf> {
    appimage_from(std::env::var_os("APPIMAGE").map(PathBuf::from))
}

fn appimage_from(var: Option<PathBuf>) -> Option<PathBuf> {
    let p = var.filter(|p| p.is_absolute())?;
    fs::metadata(&p).ok().filter(|m| m.is_file())?;
    Some(p)
}

/// Atomically replaces `target` with a copy of `new`: the copy is written
/// next to `target` (same filesystem, so the rename is atomic), made
/// executable with `target`'s permission bits, fsynced and renamed over it.
/// The previous file stays reachable as `<target>.old` (a hard link, when
/// the filesystem allows one) for [`super::rollback`] and is deleted by
/// [`super::cleanup_old`] after a healthy run of the new version.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn replace(target: &Path, new: &Path) -> io::Result<()> {
    let dir = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let name = target
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "AppImage path has no name"))?;
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(".update");
    let tmp = dir.join(tmp_name);
    let _ = fs::remove_file(&tmp);
    let staged = (|| {
        fs::copy(new, &tmp)?;
        let mut mode = fs::metadata(target).map_or(0o755, |m| m.permissions().mode() & 0o7777);
        if mode & 0o111 == 0 {
            mode |= (mode & 0o444) >> 2; // executable wherever it is readable
        }
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
        File::open(&tmp)?.sync_all()
    })();
    if let Err(e) = staged {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    let old = old_path(target);
    let _ = fs::remove_file(&old);
    let _ = fs::remove_file(healthy_marker(target));
    keep_previous(target, &old);
    if let Err(e) = fs::rename(&tmp, target) {
        let _ = fs::remove_file(&tmp);
        let _ = fs::remove_file(&old);
        return Err(e);
    }
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    let _ = fs::remove_file(new);
    Ok(())
}

/// Keeps the current AppImage reachable as `old` for a rollback: a hard
/// link when the filesystem allows one, else a full copy (FAT/exFAT media,
/// some FUSE and network filesystems refuse links). Best effort.
fn keep_previous(target: &Path, old: &Path) {
    if link(target, old).is_err() && fs::copy(target, old).is_err() {
        let _ = fs::remove_file(old);
    }
}

#[cfg(not(test))]
fn link(from: &Path, to: &Path) -> io::Result<()> {
    fs::hard_link(from, to)
}

/// Tests can make hard links fail, as on a filesystem without them.
#[cfg(test)]
fn link(from: &Path, to: &Path) -> io::Result<()> {
    if tests::NO_LINKS.with(|c| c.get()) {
        return Err(io::Error::from(io::ErrorKind::Unsupported));
    }
    fs::hard_link(from, to)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    thread_local!(pub(super) static NO_LINKS: Cell<bool> = const { Cell::new(false) });

    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("myedit-appimage-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn only_an_existing_absolute_file_counts() {
        let d = tmp("detect");
        let f = d.join("MyEdit-x86_64.AppImage");
        fs::write(&f, b"x").unwrap();
        assert_eq!(appimage_from(Some(f.clone())), Some(f));
        assert_eq!(appimage_from(None), None);
        assert_eq!(appimage_from(Some(PathBuf::from("rel.AppImage"))), None);
        assert_eq!(appimage_from(Some(d.join("missing.AppImage"))), None);
        assert_eq!(appimage_from(Some(d.clone())), None, "a directory");
    }

    #[test]
    fn replace_keeps_mode_and_old_copy() {
        let d = tmp("replace");
        let (target, new) = (d.join("MyEdit.AppImage"), d.join("dl.AppImage"));
        fs::write(&target, b"old").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o750)).unwrap();
        fs::write(&new, b"new").unwrap();
        fs::set_permissions(&new, fs::Permissions::from_mode(0o600)).unwrap();
        replace(&target, &new).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o750
        );
        assert_eq!(fs::read(old_path(&target)).unwrap(), b"old");
        assert!(!new.exists(), "the download is consumed");
        let leftovers: Vec<_> = fs::read_dir(&d)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".update"))
            .collect();
        assert!(leftovers.is_empty());
        // Rolling back puts the previous version back.
        super::super::rollback(&target);
        assert_eq!(fs::read(&target).unwrap(), b"old");
    }

    #[test]
    fn rollback_copy_when_hard_links_are_refused() {
        let d = tmp("nolink");
        let (target, new) = (d.join("MyEdit.AppImage"), d.join("dl.AppImage"));
        fs::write(&target, b"old version").unwrap();
        fs::write(&new, b"new version").unwrap();
        NO_LINKS.with(|c| c.set(true));
        let r = replace(&target, &new);
        NO_LINKS.with(|c| c.set(false));
        r.unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new version");
        assert_eq!(fs::read(old_path(&target)).unwrap(), b"old version");
        super::super::rollback(&target);
        assert_eq!(fs::read(&target).unwrap(), b"old version");
    }

    #[test]
    fn non_executable_target_becomes_executable() {
        let d = tmp("mode");
        let (target, new) = (d.join("a.AppImage"), d.join("b"));
        fs::write(&target, b"old").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(&new, b"new").unwrap();
        replace(&target, &new).unwrap();
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[test]
    fn failed_copy_leaves_target_untouched() {
        let d = tmp("fail");
        let target = d.join("a.AppImage");
        fs::write(&target, b"old").unwrap();
        assert!(replace(&target, &d.join("missing")).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert!(!old_path(&target).exists());
    }
}
