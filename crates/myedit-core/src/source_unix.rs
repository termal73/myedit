//! Unix (Linux) counterparts of the Windows-specific file handling in
//! `source.rs`. Kept in their own file so the Windows I/O code can evolve
//! without touching them.
//!
//! * Windows denies write sharing while a file is mapped; Unix has no such
//!   lock. A read lease (`F_SETLEASE`) is refused while any other process has
//!   the file open for writing, which is exactly the "shared write" case.
//! * `GetDriveTypeW` → `statfs` filesystem magic (network / FUSE / optical)
//!   plus the block device's sysfs entry (removable flag, USB or MMC bus).
//! * Creation time and FILE_ATTRIBUTE_* → permission bits and owner of the
//!   replaced file.
//! * After the rename of an atomic save the directory is fsynced so the new
//!   entry survives a crash.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

/// Opens `path` for reading. The flag is true when another process holds
/// the file open for writing (a live log, for example): its in-place writes
/// may then show through our mapping.
pub(crate) fn open_shared(path: &Path) -> io::Result<(File, bool)> {
    // Opening a FIFO waits for a writer, forever.
    use std::os::unix::fs::FileTypeExt;
    let t = fs::metadata(path)?.file_type();
    if t.is_fifo() || t.is_socket() || t.is_char_device() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no es un archivo normal",
        ));
    }
    let file = File::open(path)?;
    let shared = other_writer(&file);
    Ok((file, shared))
}

/// `fcntl` command choosing the lease-break signal (`<fcntl.h>`, the same
/// value on every Linux architecture; not exported by the libc crate).
#[cfg(target_os = "linux")]
const F_SETSIG: libc::c_int = 10;

#[cfg(target_os = "linux")]
fn other_writer(file: &File) -> bool {
    use std::os::fd::AsRawFd;
    let fd = file.as_raw_fd();
    // While the probe lease is held, another process opening the file for
    // writing makes the kernel send us a lease-break signal: SIGIO by
    // default, whose default action terminates the process. Route it to a
    // dedicated real-time signal with a no-op handler first; without one,
    // skip the probe.
    let Some(sig) = lease_signal() else {
        return false;
    };
    // SAFETY: plain fcntl calls on a descriptor we own.
    unsafe {
        if libc::fcntl(fd, F_SETSIG, sig) != 0 {
            return false;
        }
        if libc::fcntl(fd, libc::F_SETLEASE, libc::F_RDLCK) == 0 {
            libc::fcntl(fd, libc::F_SETLEASE, libc::F_UNLCK);
            return false;
        }
    }
    // EAGAIN: open for writing elsewhere. EACCES (not the owner), EINVAL
    // (NFS, FUSE, ...) and the rest: unknown, assume nobody is writing.
    io::Error::last_os_error().raw_os_error() == Some(libc::EAGAIN)
}

#[cfg(not(target_os = "linux"))]
fn other_writer(_file: &File) -> bool {
    false
}

/// A real-time signal reserved for lease breaks, with a handler that does
/// nothing (installed once). The highest one still at its default action is
/// taken, so signals other code installed are left alone.
#[cfg(target_os = "linux")]
pub(crate) fn lease_signal() -> Option<libc::c_int> {
    use std::sync::OnceLock;
    static SIG: OnceLock<Option<libc::c_int>> = OnceLock::new();
    extern "C" fn lease_break(_: libc::c_int) {}
    *SIG.get_or_init(|| {
        // SAFETY: sigaction with properly initialised structs; the handler
        // only returns.
        unsafe {
            for sig in (libc::SIGRTMIN()..=libc::SIGRTMAX()).rev() {
                let mut old: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(sig, std::ptr::null(), &mut old) != 0
                    || old.sa_sigaction != libc::SIG_DFL
                {
                    continue;
                }
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = lease_break as *const () as usize;
                sa.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut sa.sa_mask);
                if libc::sigaction(sig, &sa, std::ptr::null_mut()) == 0 {
                    return Some(sig);
                }
            }
            None
        }
    })
}

/// Whether the file at `path` must not be memory-mapped: a read error under
/// the mapping (link lost, media removed, file server gone) raises SIGBUS
/// and kills the process, so such files are copied first.
#[cfg(target_os = "linux")]
pub(crate) fn needs_local_copy(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c` is NUL-terminated and `st` is a properly sized out-param.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return false;
    }
    if fs_type_needs_copy(st.f_type as u64 as u32) {
        return true;
    }
    fs::metadata(path).is_ok_and(|m| block_device_is_removable(m.dev()))
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn needs_local_copy(_path: &Path) -> bool {
    false
}

/// `statfs` `f_type` of filesystems whose files can vanish under a mapping:
/// network filesystems, FUSE (sshfs, gvfs, rclone, ntfs-3g, virtiofs VM
/// shares, ...), 9p (WSL drives, VM shares), cluster filesystems (OCFS2,
/// GFS2: other nodes truncate files) and optical media.
pub(crate) fn fs_type_needs_copy(magic: u32) -> bool {
    const COPY: [u32; 18] = [
        0x6969,      // NFS
        0x517B,      // SMB
        0xFF53_4D42, // CIFS
        0xFE53_4D42, // SMB2 (ksmbd/cifs.ko)
        0x6573_5546, // FUSE
        0x0102_1997, // 9P (v9fs)
        0x7375_7245, // CODA
        0x5346_414F, // AFS
        0x6B41_4653, // kAFS
        0x564C,      // NCP
        0x00C3_6400, // CEPH
        0x0BD0_0BD0, // LUSTRE
        0x4750_4653, // GPFS
        0x9660,      // ISO 9660
        0x1501_3346, // UDF
        0x2401_1975, // ORANGEFS (pvfs2)
        0x7461_636F, // OCFS2
        0x0116_1970, // GFS2
    ];
    COPY.contains(&magic)
}

/// Whether the block device `dev` (an `st_dev`) is removable media or sits
/// on a USB / SD-card bus (USB disks often report `removable` = 0).
#[cfg(target_os = "linux")]
fn block_device_is_removable(dev: u64) -> bool {
    let (major, minor) = (libc::major(dev), libc::minor(dev));
    if major == 0 {
        return false; // anonymous device: tmpfs, overlay, btrfs subvolume
    }
    let link = format!("/sys/dev/block/{major}:{minor}");
    let Ok(real) = fs::canonicalize(&link) else {
        return false;
    };
    let flag =
        |dir: &Path| fs::read_to_string(dir.join("removable")).is_ok_and(|s| s.trim() == "1");
    // A partition has no `removable` of its own; its disk is the parent.
    if flag(&real) || real.parent().is_some_and(flag) {
        return true;
    }
    sysfs_path_is_hotplug_bus(&real.to_string_lossy())
}

/// Canonical sysfs path of a block device on a USB or MMC (SD card) bus.
pub(crate) fn sysfs_path_is_hotplug_bus(p: &str) -> bool {
    p.contains("/usb") || p.contains("/mmc_host/")
}

/// Carries the permission bits and (best effort, needs privileges for a
/// foreign owner) the owner and group of the replaced file over to `file`.
pub(crate) fn preserve_owner_mode(file: &File, meta: &fs::Metadata) -> io::Result<()> {
    // Owner first: a successful chown clears setuid/setgid, the chmod after
    // it puts them back.
    let _ = std::os::unix::fs::fchown(file, Some(meta.uid()), Some(meta.gid()));
    file.set_permissions(fs::Permissions::from_mode(meta.mode() & 0o7777))
}

/// Windows refuses to rename over a read-only file; POSIX `rename` only
/// needs write access to the directory and would silently replace it. Keep
/// the Windows behaviour: a target without any write permission bit is not
/// replaced (the caller then reports "solo lectura", see `replace_blocker`).
pub(crate) fn refuse_read_only_target(to: &Path) -> io::Result<()> {
    match fs::metadata(to) {
        Ok(m) if m.is_file() && m.permissions().readonly() => {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        }
        Ok(m) if m.is_file() => foreign_owner(&m).map_or(Ok(()), Err),
        _ => Ok(()),
    }
}

/// Replacing a file by rename gives the new file our owner. For a file of
/// another user (a colleague's file in a shared, group-writable folder)
/// that change cannot be undone without privileges (`fchown` fails), so
/// the save is refused with an explanation instead of silently taking the
/// file over; "Guardar como" still works. Root keeps the owner and is not
/// affected.
pub(crate) fn foreign_owner(meta: &fs::Metadata) -> Option<io::Error> {
    // SAFETY: plain libc call.
    let me = unsafe { libc::geteuid() };
    if me == 0 || meta.uid() == me {
        return None;
    }
    let who = user_name(meta.uid()).unwrap_or_else(|| format!("uid {}", meta.uid()));
    Some(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "El archivo pertenece a otro usuario ({who}): al reemplazarlo pasaría a ser tuyo. Guárdalo con «Guardar como»"
        ),
    ))
}

fn user_name(uid: u32) -> Option<String> {
    let mut buf = vec![0 as libc::c_char; 4096];
    // SAFETY: `pw`/`out` are valid out-params and `buf` outlives the call;
    // the name points into `buf` when the lookup succeeds.
    unsafe {
        let mut pw: libc::passwd = std::mem::zeroed();
        let mut out: *mut libc::passwd = std::ptr::null_mut();
        let r = libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr(), buf.len(), &mut out);
        if r != 0 || out.is_null() || pw.pw_name.is_null() {
            return None;
        }
        Some(
            std::ffi::CStr::from_ptr(pw.pw_name)
                .to_string_lossy()
                .into_owned(),
        )
    }
}

/// Copies the extended attributes of the file `from` (POSIX ACLs, SELinux
/// labels, `user.*` metadata) onto `to`, best effort: attributes we may not
/// set (other namespaces without privileges) are skipped. Symbolic links
/// are followed: the attributes are those of the file that is replaced.
#[cfg(target_os = "linux")]
pub(crate) fn copy_xattrs(from: &Path, to: &File) {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    let Ok(src) = std::ffi::CString::new(from.as_os_str().as_bytes()) else {
        return;
    };
    // SAFETY: NUL-terminated path, buffers sized by the preceding query
    // and checked return values.
    unsafe {
        let n = libc::listxattr(src.as_ptr(), std::ptr::null_mut(), 0);
        if n <= 0 {
            return;
        }
        let mut names = vec![0u8; n as usize];
        let n = libc::listxattr(src.as_ptr(), names.as_mut_ptr().cast(), names.len());
        if n <= 0 {
            return;
        }
        names.truncate(n as usize);
        for name in names.split(|&b| b == 0).filter(|n| !n.is_empty()) {
            let Ok(cname) = std::ffi::CString::new(name) else {
                continue;
            };
            let len = libc::getxattr(src.as_ptr(), cname.as_ptr(), std::ptr::null_mut(), 0);
            if len < 0 {
                continue;
            }
            let mut value = vec![0u8; len as usize];
            let len = libc::getxattr(
                src.as_ptr(),
                cname.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            );
            if len < 0 {
                continue;
            }
            libc::fsetxattr(
                to.as_raw_fd(),
                cname.as_ptr(),
                value.as_ptr().cast(),
                len as usize,
                0,
            );
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn copy_xattrs(_from: &Path, _to: &File) {}

/// Makes a rename into `to`'s directory durable (fsync of the directory).
/// Failures are ignored: some filesystems refuse to fsync directories.
pub(crate) fn sync_parent_dir(to: &Path) {
    let dir = match to.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn fs_types() {
        // NFS, CIFS, FUSE (also virtiofs), 9p, ISO 9660, OCFS2, GFS2
        for m in [
            0x6969,
            0xFF53_4D42,
            0x6573_5546,
            0x0102_1997,
            0x9660,
            0x7461_636F,
            0x0116_1970,
        ] {
            assert!(fs_type_needs_copy(m), "{m:#x}");
        }
        // ext4, xfs, btrfs, tmpfs, overlayfs
        for m in [0xEF53, 0x5846_5342, 0x9123_683E, 0x0102_1994, 0x794C_7630] {
            assert!(!fs_type_needs_copy(m), "{m:#x}");
        }
    }

    #[test]
    fn hotplug_buses() {
        assert!(sysfs_path_is_hotplug_bus(
            "/sys/devices/pci0000:00/0000:00:14.0/usb2/2-1/2-1:1.0/host6/target6:0:0/6:0:0:0/block/sdb/sdb1"
        ));
        assert!(sysfs_path_is_hotplug_bus(
            "/sys/devices/platform/fe320000.mmc/mmc_host/mmc1/mmc1:aaaa/block/mmcblk1/mmcblk1p1"
        ));
        assert!(!sysfs_path_is_hotplug_bus(
            "/sys/devices/pci0000:00/0000:00:1d.0/0000:3d:00.0/nvme/nvme0/nvme0n1/nvme0n1p2"
        ));
    }

    #[test]
    fn temp_dir_is_local() {
        let p = std::env::temp_dir().join(format!("myedit-local-{}", std::process::id()));
        fs::write(&p, b"x").unwrap();
        // /tmp is tmpfs or a local disk on CI and dev machines.
        assert!(!needs_local_copy(&p));
        fs::remove_file(&p).unwrap();
    }

    #[test]
    fn writer_elsewhere_is_reported() {
        let p = std::env::temp_dir().join(format!("myedit-lease-{}", std::process::id()));
        fs::write(&p, b"x").unwrap();
        let (_f, shared) = open_shared(&p).unwrap();
        assert!(!shared, "nobody writes it");
        let mut w = fs::OpenOptions::new().append(true).open(&p).unwrap();
        w.write_all(b"y").unwrap();
        let (_f, shared) = open_shared(&p).unwrap();
        // Leases need a lease-capable filesystem (tmpfs/ext4: yes).
        if cfg!(target_os = "linux") {
            assert!(shared, "open for writing by another handle");
        }
        drop(w);
        fs::remove_file(&p).unwrap();
    }

    #[test]
    fn owner_and_mode_are_carried_over() {
        let dir = std::env::temp_dir();
        let old = dir.join(format!("myedit-mode-old-{}", std::process::id()));
        let new = dir.join(format!("myedit-mode-new-{}", std::process::id()));
        fs::write(&old, b"x").unwrap();
        fs::set_permissions(&old, fs::Permissions::from_mode(0o640)).unwrap();
        let f = File::create(&new).unwrap();
        preserve_owner_mode(&f, &fs::metadata(&old).unwrap()).unwrap();
        assert_eq!(fs::metadata(&new).unwrap().mode() & 0o7777, 0o640);
        fs::remove_file(&old).unwrap();
        fs::remove_file(&new).unwrap();
    }
}
