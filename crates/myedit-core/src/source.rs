//! Immutable byte sources: a memory-mapped file or an owned buffer.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use memmap2::Mmap;

use crate::direct::{self, AlignedBuf};

enum Data {
    Owned(Box<[u8]>),
    Mapped(Mmap),
}

/// Removes a file when dropped (used for temporary files we own).
struct Cleanup(Mutex<Option<PathBuf>>);

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(p) = self.0.get_mut().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = fs::remove_file(p);
        }
    }
}

/// An immutable byte buffer. Field order matters: the mapping and the
/// unbuffered handle are dropped before the file handle, and the handle
/// before the optional file deletion.
pub(crate) struct Source {
    /// SIGBUS protection of the mapping (Unix): unregistered before the
    /// mapping goes away.
    #[cfg(unix)]
    _guard: Option<crate::sigbus_unix::MapGuard>,
    data: Data,
    start: usize,
    path: Mutex<Option<PathBuf>>,
    /// Unbuffered handle for bulk reads (see [`Source::enable_direct`]).
    direct: OnceLock<Option<direct::Direct>>,
    /// False when another process may write the file: unbuffered reads would
    /// bypass its cached writes, so bulk passes stay on the mapping.
    allow_direct: bool,
    /// A temp file we created (and may still hold open for writing): the
    /// unbuffered handle must share writing with our own handle.
    owned_temp: bool,
    /// An unbuffered read came back short: the file shrank under us.
    short_read: AtomicBool,
    /// Bulk reads look first whether the system already has the data in
    /// memory (see [`Source::cached`]).
    adaptive: AtomicBool,
    /// Reads left before looking again after not finding it.
    skip_probe: AtomicU64,
    _file: Option<File>,
    _cleanup: Cleanup,
}

impl Source {
    pub(crate) fn from_vec(v: Vec<u8>) -> Source {
        Source {
            #[cfg(unix)]
            _guard: None,
            data: Data::Owned(v.into_boxed_slice()),
            start: 0,
            path: Mutex::new(None),
            direct: OnceLock::new(),
            allow_direct: false,
            owned_temp: false,
            short_read: AtomicBool::new(false),
            adaptive: AtomicBool::new(false),
            skip_probe: AtomicU64::new(0),
            _file: None,
            _cleanup: Cleanup(Mutex::new(None)),
        }
    }

    /// Maps `file` read-only. Zero-length files (which cannot be mapped on
    /// Windows) become an empty owned buffer. When `delete_on_drop` is set the
    /// file at `path` is removed after the mapping and handle are released.
    pub(crate) fn map(
        file: File,
        path: Option<PathBuf>,
        delete_on_drop: bool,
    ) -> io::Result<Source> {
        let len = file.metadata()?.len();
        let data = if len == 0 {
            Data::Owned(Box::new([]))
        } else {
            // SAFETY: the mapping is read-only. The file is opened without
            // write sharing whenever possible (see `open_shared`), so no other
            // process can modify it while mapped; when write sharing had to be
            // granted the document reports `shared_write()` and the caller
            // accepts that concurrent in-place writes may show through. Unix
            // has no such lock: in-place writes may show through, and a
            // truncation by another process is caught by `sigbus_unix`.
            Data::Mapped(unsafe { Mmap::map(&file)? })
        };
        let cleanup = Cleanup(Mutex::new(if delete_on_drop { path.clone() } else { None }));
        #[cfg(unix)]
        let _guard = match &data {
            Data::Mapped(m) => crate::sigbus_unix::guard(m.as_ptr(), m.len()),
            Data::Owned(_) => None,
        };
        Ok(Source {
            #[cfg(unix)]
            _guard,
            data,
            start: 0,
            path: Mutex::new(path),
            direct: OnceLock::new(),
            allow_direct: true,
            owned_temp: delete_on_drop,
            short_read: AtomicBool::new(false),
            adaptive: AtomicBool::new(false),
            skip_probe: AtomicU64::new(0),
            _file: Some(file),
            _cleanup: cleanup,
        })
    }

    /// Skips the first `start` bytes (used to hide a BOM).
    pub(crate) fn with_start(mut self, start: usize) -> Source {
        self.start = start.min(self.raw().len());
        self
    }

    /// Keeps bulk passes on the mapping (the file is shared for writing).
    pub(crate) fn without_direct(mut self) -> Source {
        self.allow_direct = false;
        self
    }

    /// Opens a second, unbuffered handle so that bulk sequential passes
    /// ([`Source::read_direct`]) read the file without growing the working
    /// set or the system file cache. No-op for in-memory buffers, files
    /// shared for writing, or if the handle cannot be opened.
    pub(crate) fn enable_direct(&self) {
        if !self.allow_direct {
            return;
        }
        if let (Data::Mapped(_), Some(f)) = (&self.data, &self._file) {
            self.direct
                .get_or_init(|| direct::Direct::open(f, self.owned_temp).ok());
        }
    }

    /// Bulk reads use the system cache for the parts that are already in it.
    pub(crate) fn set_adaptive(&self) {
        self.adaptive.store(true, Ordering::Relaxed);
    }

    /// `bytes()[off..off + len]` when the system already holds it in memory
    /// (reading it again from disk would be several times slower). Four
    /// pages of the mapping are touched: one that is in memory answers in
    /// about a microsecond, one that has to come from disk takes 50 or
    /// more. After a miss the next reads do not ask, so a file that is not
    /// cached costs next to nothing. The pages used by this thread's
    /// previous call leave the working set (they stay in the cache).
    pub(crate) fn cached(&self, off: u64, len: usize) -> Option<&[u8]> {
        /// Slowest answer of the four pages taken as "in memory".
        const LIMIT: Duration = Duration::from_micros(40);
        const SKIP: u64 = 16;
        if !self.adaptive.load(Ordering::Relaxed) || len == 0 {
            return None;
        }
        let skip = |n: u64| n.checked_sub(1);
        if self
            .skip_probe
            .try_update(Ordering::Relaxed, Ordering::Relaxed, skip)
            .is_ok()
        {
            return None;
        }
        let off = usize::try_from(off).ok()?;
        let s = self.bytes().get(off..off.checked_add(len)?)?;
        let t = std::time::Instant::now();
        for i in 0..4 {
            std::hint::black_box(s[(len - 1) / 3 * i]);
            if t.elapsed() > LIMIT {
                self.skip_probe.store(SKIP, Ordering::Relaxed);
                return None;
            }
        }
        #[cfg(windows)]
        {
            use std::cell::Cell;
            use windows_sys::Win32::System::Memory::VirtualUnlock;
            thread_local!(static LAST: Cell<(usize, usize)> = const { Cell::new((0, 0)) });
            let (p, n) = LAST.replace((s.as_ptr() as usize, len));
            if n > 0 {
                // SAFETY: on pages that are not locked it only takes them
                // out of the working set; on an address no longer mapped it
                // fails. It never changes what memory holds.
                unsafe { VirtualUnlock(p as *const _, n) };
            }
        }
        Some(s)
    }

    /// Whether bulk reads go through [`Source::read_direct`].
    #[inline]
    pub(crate) fn has_direct(&self) -> bool {
        matches!(self.direct.get(), Some(Some(_)))
    }

    /// Reads `bytes()[off..off + len]` with unbuffered I/O into `buf` and
    /// returns it. Fails if direct reads are not enabled or the read fails
    /// (callers then fall back to the mapping).
    pub(crate) fn read_direct<'b>(
        &self,
        off: u64,
        len: usize,
        buf: &'b mut AlignedBuf,
    ) -> io::Result<&'b [u8]> {
        let Some(Some(d)) = self.direct.get() else {
            return Err(io::Error::from(io::ErrorKind::Unsupported));
        };
        let total = self.raw().len() as u64;
        let abs = self.start as u64 + off;
        if abs + len as u64 > total {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        let r = d.read(abs, len, total, buf);
        if matches!(&r, Err(e) if e.kind() == io::ErrorKind::UnexpectedEof) {
            // Within the mapped length but past the end of the file: it
            // shrank (the mapping reports the same through `sigbus_unix`).
            self.short_read.store(true, Ordering::Relaxed);
        }
        r
    }

    /// True when the mapped file no longer holds all the bytes the mapping
    /// had when it was made (another program truncated or rewrote it in
    /// place): those bytes now read as NULs, so the content is not what was
    /// loaded. Checked through the open handle (renames do not matter),
    /// plus every fault the mapping absorbed and every short unbuffered
    /// read, so mapped and unbuffered reads report the same.
    pub(crate) fn damaged(&self) -> bool {
        let Data::Mapped(m) = &self.data else {
            return false;
        };
        #[cfg(unix)]
        if self._guard.as_ref().is_some_and(|g| g.faults() > 0) {
            return true;
        }
        self.short_read.load(Ordering::Relaxed)
            || self
                ._file
                .as_ref()
                .and_then(|f| f.metadata().ok())
                .is_some_and(|meta| meta.len() < m.len() as u64)
    }

    fn raw(&self) -> &[u8] {
        match &self.data {
            Data::Owned(b) => b,
            Data::Mapped(m) => m,
        }
    }

    #[inline]
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.raw()[self.start..]
    }

    pub(crate) fn path(&self) -> Option<PathBuf> {
        self.path.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Deletes the file at `p` once this source is dropped (the document
    /// took over a temporary file, see `Document::open_staged`).
    pub(crate) fn delete_on_drop(&self, p: PathBuf) {
        *self._cleanup.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(p);
    }

    /// The mapped file was renamed to `to`: record the new path and stop
    /// deleting it on drop (it is no longer a temporary file).
    pub(crate) fn relocate(&self, to: PathBuf) {
        *self._cleanup.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.path.lock().unwrap_or_else(|e| e.into_inner()) = Some(to);
    }
}

/// Opens `path` for reading with a share mode that lets other processes read
/// it (and rename/delete it, which is what makes our own atomic save work
/// while the file is mapped). Write sharing is denied so nobody can modify the
/// bytes under our mapping; if another process already holds the file open
/// for writing (a live log file, for example) we retry granting write sharing
/// and report it through the returned flag.
#[cfg(windows)]
pub(crate) fn open_shared(path: &Path) -> io::Result<(File, bool)> {
    use std::os::windows::fs::OpenOptionsExt;
    const SHARE_READ: u32 = 0x1;
    const SHARE_WRITE: u32 = 0x2;
    const SHARE_DELETE: u32 = 0x4;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    match fs::OpenOptions::new()
        .read(true)
        .share_mode(SHARE_READ | SHARE_DELETE)
        .open(path)
    {
        Ok(f) => Ok((f, false)),
        Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => fs::OpenOptions::new()
            .read(true)
            .share_mode(SHARE_READ | SHARE_WRITE | SHARE_DELETE)
            .open(path)
            .map(|f| (f, true)),
        Err(e) => Err(e),
    }
}

#[cfg(unix)]
pub(crate) use crate::source_unix::open_shared;

#[cfg(not(any(windows, unix)))]
pub(crate) fn open_shared(path: &Path) -> io::Result<(File, bool)> {
    File::open(path).map(|f| (f, false))
}

/// Renames `from` over `to`. An access-denied / sharing-violation failure
/// (antivirus or indexer briefly holding the target) is retried once after
/// 50 ms, as EmEditor does.
pub(crate) fn rename_with_retry(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    if fault::take_rename_failure() {
        return Err(io::Error::from(io::ErrorKind::PermissionDenied));
    }
    #[cfg(unix)]
    crate::source_unix::refuse_read_only_target(to)?;
    let r = match fs::rename(from, to) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(32) => {
            std::thread::sleep(Duration::from_millis(50));
            fs::rename(from, to)
        }
        r => r,
    };
    #[cfg(unix)]
    if r.is_ok() {
        crate::source_unix::sync_parent_dir(to);
    }
    r
}

/// Test-only fault injection: make the next `n` renames on this thread fail.
#[cfg(test)]
pub(crate) mod fault {
    use std::cell::Cell;

    thread_local!(static FAIL_RENAMES: Cell<u32> = const { Cell::new(0) });

    pub(crate) fn fail_next_renames(n: u32) {
        FAIL_RENAMES.with(|c| c.set(n));
    }

    pub(crate) fn take_rename_failure() -> bool {
        FAIL_RENAMES.with(|c| {
            let n = c.get();
            c.set(n.saturating_sub(1));
            n > 0
        })
    }
}

/// Why `target` cannot be replaced by a rename, when the cause is one the
/// user can act on: the file is read-only, or another program holds it open
/// without delete sharing (Excel, for example). `None` when neither applies.
pub(crate) fn replace_blocker(target: &Path) -> Option<io::Error> {
    let meta = fs::metadata(target).ok()?;
    if meta.permissions().readonly() {
        return Some(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "El archivo es de solo lectura",
        ));
    }
    #[cfg(unix)]
    if let Some(e) = crate::source_unix::foreign_owner(&meta) {
        return Some(e);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};
        use windows_sys::Win32::Storage::FileSystem::{
            DELETE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        // Replacing needs DELETE access, which is refused while another
        // process holds the file open without FILE_SHARE_DELETE.
        let probe = fs::OpenOptions::new()
            .access_mode(DELETE)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(target);
        if let Err(e) = probe {
            let code = e.raw_os_error();
            if code == Some(ERROR_SHARING_VIOLATION as i32) {
                return Some(io::Error::new(
                    io::ErrorKind::ResourceBusy,
                    "Otro programa tiene el archivo abierto (p. ej. Excel); ciérralo y vuelve a guardar",
                ));
            }
            if code == Some(ERROR_ACCESS_DENIED as i32) {
                return Some(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Acceso denegado al reemplazar el archivo",
                ));
            }
        }
    }
    None
}

/// Whether the file at `path` must not be memory-mapped: on network shares
/// and removable media a read error under the mapping (link lost, media
/// removed) raises EXCEPTION_IN_PAGE_ERROR and kills the process, so such
/// files are copied to a local temporary file (or memory) first.
#[cfg(windows)]
pub(crate) fn needs_local_copy(path: &Path) -> bool {
    match volume_root(path) {
        Some(VolumeRoot::Unc) => true,
        Some(VolumeRoot::Drive(letter)) => {
            let root: Vec<u16> = format!("{}:\\", letter as char)
                .encode_utf16()
                .chain([0])
                .collect();
            // SAFETY: `root` is a NUL-terminated UTF-16 string that outlives the call.
            let kind =
                unsafe { windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(root.as_ptr()) };
            drive_type_needs_copy(kind)
        }
        None => false,
    }
}

#[cfg(unix)]
pub(crate) use crate::source_unix::needs_local_copy;

#[cfg(not(any(windows, unix)))]
pub(crate) fn needs_local_copy(_path: &Path) -> bool {
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) enum VolumeRoot {
    /// `\\server\share\...` (also `\\?\UNC\...`): always remote.
    Unc,
    /// A drive letter (`C:\...`, `\\?\C:\...`), upper case.
    Drive(u8),
}

/// Volume of `path` (made absolute first).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn volume_root(path: &Path) -> Option<VolumeRoot> {
    use std::path::{Component, Prefix};
    let abs = std::path::absolute(path).ok()?;
    match abs.components().next()? {
        Component::Prefix(p) => match p.kind() {
            Prefix::UNC(..) | Prefix::VerbatimUNC(..) => Some(VolumeRoot::Unc),
            Prefix::Disk(l) | Prefix::VerbatimDisk(l) => {
                Some(VolumeRoot::Drive(l.to_ascii_uppercase()))
            }
            Prefix::Verbatim(_) | Prefix::DeviceNS(_) => None,
        },
        _ => None,
    }
}

/// `GetDriveTypeW` result: copy instead of mapping? Remote (4), removable
/// (2) and CD-ROM (5) volumes can disappear under a mapping.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn drive_type_needs_copy(kind: u32) -> bool {
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_REMOTE: u32 = 4;
    const DRIVE_CDROM: u32 = 5;
    matches!(kind, DRIVE_REMOVABLE | DRIVE_REMOTE | DRIVE_CDROM)
}

/// Attributes of an existing file worth carrying over to its replacement
/// (hidden, system, archive, not-content-indexed), or 0.
pub(crate) fn preserved_attributes(meta: &fs::Metadata) -> u32 {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const KEEP: u32 = 0x2 | 0x4 | 0x20 | 0x2000;
        meta.file_attributes() & KEEP
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        0
    }
}

/// Copies the creation time (Windows) or the permission bits and owner
/// (Unix) of the replaced file onto `file`.
pub(crate) fn preserve_created(file: &File, meta: &fs::Metadata) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTimesExt;
        if let Ok(created) = meta.created() {
            file.set_times(fs::FileTimes::new().set_created(created))?;
        }
    }
    #[cfg(unix)]
    crate::source_unix::preserve_owner_mode(file, meta)?;
    #[cfg(not(any(windows, unix)))]
    let _ = (file, meta);
    Ok(())
}

/// Gives `to` the access list of `from` when it has one of its own (an
/// inherited one is the folder's, which `to` already has), and the mark of
/// files downloaded from the Internet (`Zone.Identifier`).
#[cfg(windows)]
pub(crate) fn copy_security(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        GetNamedSecurityInfoW, SetNamedSecurityInfoW, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        GetAce, GetSecurityDescriptorControl, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION,
        INHERITED_ACE, PROTECTED_DACL_SECURITY_INFORMATION, SE_DACL_PROTECTED,
        UNPROTECTED_DACL_SECURITY_INFORMATION,
    };
    let wide = |p: &Path| -> Vec<u16> { p.as_os_str().encode_wide().chain([0]).collect() };
    let (src, dst) = (wide(from), wide(to));
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut sd = std::ptr::null_mut();
    // SAFETY: NUL-terminated names and out pointers valid for the call;
    // `dacl` points into `sd`, freed after its last use.
    let r = unsafe {
        let r = GetNamedSecurityInfoW(
            src.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut sd,
        );
        if r != 0 {
            // No access lists here (FAT, some shares): nothing to keep.
            0
        } else {
            let (mut control, mut rev) = (0, 0);
            GetSecurityDescriptorControl(sd, &mut control, &mut rev);
            let protected = control & SE_DACL_PROTECTED != 0;
            let own = !dacl.is_null()
                && (0..u32::from((*dacl).AceCount)).any(|i| {
                    let mut ace = std::ptr::null_mut();
                    GetAce(dacl, i, &mut ace) != 0
                        && u32::from((*ace.cast::<ACE_HEADER>()).AceFlags) & INHERITED_ACE == 0
                });
            let r = if protected || own {
                let how = if protected {
                    PROTECTED_DACL_SECURITY_INFORMATION
                } else {
                    UNPROTECTED_DACL_SECURITY_INFORMATION
                };
                SetNamedSecurityInfoW(
                    dst.as_ptr(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | how,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    dacl,
                    std::ptr::null_mut(),
                )
            } else {
                0
            };
            LocalFree(sd);
            r
        }
    };
    if r != 0 {
        return Err(io::Error::from_raw_os_error(r as i32));
    }
    let zone = |p: &Path| {
        let mut n = p.as_os_str().to_os_string();
        n.push(":Zone.Identifier");
        PathBuf::from(n)
    };
    if let Ok(z) = fs::read(zone(from)) {
        let _ = fs::write(zone(to), z);
    }
    Ok(())
}

/// Identity of a file: (device / volume, inode / file index) and its number
/// of hard links.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileIdent {
    pub(crate) id: (u64, u64),
    pub(crate) links: u64,
}

#[cfg(unix)]
fn ident_of_meta(m: &fs::Metadata) -> FileIdent {
    use std::os::unix::fs::MetadataExt;
    FileIdent {
        id: (m.dev(), m.ino()),
        links: m.nlink(),
    }
}

/// Identity of an open file.
pub(crate) fn identify_file(f: &File) -> Option<FileIdent> {
    #[cfg(unix)]
    {
        f.metadata().ok().map(|m| ident_of_meta(&m))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };
        // SAFETY: valid handle owned by `f`, properly sized out-param.
        unsafe {
            let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
            if GetFileInformationByHandle(f.as_raw_handle() as _, &mut info) == 0 {
                return None;
            }
            Some(FileIdent {
                id: (
                    info.dwVolumeSerialNumber as u64,
                    (info.nFileIndexHigh as u64) << 32 | info.nFileIndexLow as u64,
                ),
                links: info.nNumberOfLinks as u64,
            })
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = f;
        None
    }
}

/// Identity of the file at `path` (following symbolic links).
pub(crate) fn identify(path: &Path) -> Option<FileIdent> {
    #[cfg(unix)]
    {
        fs::metadata(path).ok().map(|m| ident_of_meta(&m))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        // No access rights: never conflicts with how others opened it.
        let f = fs::OpenOptions::new()
            .access_mode(0)
            .share_mode(0x1 | 0x2 | 0x4)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .ok()?;
        identify_file(&f)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

/// Replaces the file `path` with new content the way a document save does:
/// symbolic links are followed, `fill` writes the whole new content into a
/// private temp file next to the real target (`.myedit-{pid}-{n}.tmp`,
/// carrying over the hidden/system attributes), the replaced file's
/// creation time / owner / permissions are applied, the data is synced and
/// the temp file is renamed over the target (retrying a briefly held
/// target). On any failure the temp file is removed and the original is
/// untouched; a read-only or locked target is reported as such.
pub fn replace_file_with(
    path: &Path,
    fill: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    replace_file_with_gate(path, fill, || Ok(()))
}

/// [`replace_file_with`] that asks `gate` right before the rename (after
/// the new content is written and synced): an error from it leaves the
/// target untouched and removes the temp file. A background writer uses it
/// to check, at the last moment, that the target may still be replaced.
pub fn replace_file_with_gate(
    path: &Path,
    fill: impl FnOnce(&mut File) -> io::Result<()>,
    gate: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let real = resolve_save_target(path)?;
    let old = fs::metadata(&real).ok().filter(|m| m.is_file());
    if old.as_ref().is_some_and(|m| m.permissions().readonly()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "El archivo es de solo lectura",
        ));
    }
    let dir = match real.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let mut tmp = TempFile::create_in(&dir, old.as_ref().map_or(0, preserved_attributes))?;
    let mut file = tmp.take_file().expect("new temp file has a handle");
    fill(&mut file)?;
    if let Some(m) = &old {
        preserve_created(&file, m)?;
        #[cfg(not(unix))]
        let _ = fs::set_permissions(&tmp.path, m.permissions());
    }
    file.sync_all()?;
    drop(file);
    gate()?;
    if let Err(e) = rename_with_retry(&tmp.path, &real) {
        return Err(replace_blocker(&real).unwrap_or(e));
    }
    let _ = tmp.disarm();
    Ok(())
}

/// The file a save to `path` must really write: symbolic links (on Windows
/// also file symlinks) are followed, so the link stays a link and the file
/// it points to (maybe on another filesystem) gets the new content. A path
/// that does not exist is returned as is (a new file); a link whose target
/// does not exist is an error.
pub(crate) fn resolve_save_target(path: &Path) -> io::Result<PathBuf> {
    let mut cur = path.to_path_buf();
    for _ in 0..40 {
        match fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => {
                let to = fs::read_link(&cur)?;
                cur = if to.is_absolute() {
                    to
                } else {
                    match cur.parent() {
                        Some(dir) => dir.join(to),
                        None => to,
                    }
                };
            }
            Ok(_) => return Ok(cur),
            Err(e) if e.kind() == io::ErrorKind::NotFound && cur != path => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "El enlace simbólico «{}» apunta a «{}», que no existe",
                        path.display(),
                        cur.display()
                    ),
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(cur),
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "Demasiados enlaces simbólicos encadenados en «{}»",
            path.display()
        ),
    ))
}

/// Writes the content of `from` directly into the existing file `to` (no
/// rename: its inode, hard links, owner, permissions and attributes stay),
/// trims it to that length and flushes it to disk. Not atomic: a failure
/// half-way leaves `to` incomplete.
pub(crate) fn copy_in_place(from: &Path, to: &Path, progress: &AtomicU64) -> io::Result<u64> {
    use std::io::{Read, Write};
    let mut src = open_staged(from)?;
    let mut dst = open_for_overwrite(to)?;
    let mut buf = vec![0u8; 4 << 20];
    let mut done = 0u64;
    loop {
        let n = match src.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        dst.write_all(&buf[..n])?;
        done += n as u64;
        progress.store(done, Ordering::Relaxed);
    }
    dst.set_len(done)?;
    dst.sync_all()?;
    Ok(done)
}

/// Opens our staged copy again. In a folder others can write to, the name
/// could now be a link to one of the user's private files.
fn open_staged(from: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let f = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(from)?;
        let m = f.metadata()?;
        // SAFETY: plain call without arguments.
        if !m.is_file() || m.nlink() != 1 || m.uid() != unsafe { libc::geteuid() } {
            return Err(io::Error::other("la copia temporal ha sido sustituida"));
        }
        Ok(f)
    }
    #[cfg(not(unix))]
    File::open(from)
}

/// Opens an existing file for writing (never creates it). On Windows a
/// mapping we just released may still be closing in a background thread
/// (an index pass stopping): sharing violations are retried for a moment.
fn open_for_overwrite(to: &Path) -> io::Result<File> {
    let mut o = fs::OpenOptions::new();
    o.write(true);
    // `to` was resolved already: a link there now was put by someone else.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.custom_flags(libc::O_NOFOLLOW);
    }
    let open = || o.open(to);
    #[cfg(windows)]
    for _ in 0..100 {
        match open() {
            Err(e) if e.raw_os_error() == Some(32) => std::thread::sleep(Duration::from_millis(20)),
            r => return r,
        }
    }
    open()
}

/// Creates `path` for writing, readable only by its owner; fails when
/// anything (also a link) already has that name.
pub fn create_private(path: &Path) -> io::Result<File> {
    let mut o = fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

/// Like [`create_private`], after deleting what an interrupted run left
/// under that name (a link is deleted, never followed).
pub fn replace_private(path: &Path) -> io::Result<File> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    create_private(path)
}

/// A file we created and delete on drop unless `disarm`ed.
pub(crate) struct TempFile {
    pub(crate) path: PathBuf,
    file: Option<File>,
    armed: bool,
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

impl TempFile {
    /// Creates a new, uniquely named file `.myedit-{pid}-{n}.tmp` in `dir`
    /// (short and fixed, so a long target name cannot push it past MAX_PATH).
    /// On Windows `attributes` (FILE_ATTRIBUTE_* flags such as hidden or
    /// system) are applied at creation; ignored elsewhere.
    pub(crate) fn create_in(dir: &Path, attributes: u32) -> io::Result<TempFile> {
        let pid = std::process::id();
        loop {
            let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!(".myedit-{pid}-{n}.tmp"));
            let mut opts = fs::OpenOptions::new();
            opts.read(true).write(true).create_new(true);
            // Private until the content is written; the final permissions
            // are applied afterwards (a read-only mode would also stop the
            // unbuffered writer from reopening it for writing).
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                opts.attributes(attributes);
            }
            #[cfg(not(windows))]
            let _ = attributes;
            match opts.open(&path) {
                Ok(file) => {
                    return Ok(TempFile {
                        path,
                        file: Some(file),
                        armed: true,
                    })
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }

    pub(crate) fn file(&self) -> &File {
        self.file.as_ref().expect("temp file handle already closed")
    }

    /// Takes the open handle (e.g. to map it); the file is still deleted on
    /// drop unless disarmed.
    pub(crate) fn take_file(&mut self) -> Option<File> {
        self.file.take()
    }

    pub(crate) fn close(&mut self) {
        self.file = None;
    }

    /// Keeps the file on disk and returns its path.
    pub(crate) fn disarm(mut self) -> PathBuf {
        self.armed = false;
        self.file = None;
        std::mem::take(&mut self.path)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        self.file = None;
        if self.armed && !self.path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// The pid in a [`TempFile`] name `.myedit-{pid}-{n}.tmp`.
fn temp_file_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix(".myedit-")?.strip_suffix(".tmp")?;
    let (pid, n) = rest.split_once('-')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(pid) || !digits(n) {
        return None;
    }
    pid.parse().ok()
}

/// Deletes the temp files (`.myedit-{pid}-{n}.tmp`: spilled transform
/// output, transcoded originals, save staging) that a process which is no
/// longer running left in the system temp directory, e.g. after a crash or
/// a forced kill. Files of a live process (including this one) are never
/// touched; when liveness cannot be established the file is kept. Returns
/// how many files were deleted.
pub fn remove_stale_temp_files() -> usize {
    remove_stale_temp_files_except(&[])
}

/// [`remove_stale_temp_files`] keeping the files in `keep` (e.g. the staged
/// copy of an interrupted in-place save that a recovery file refers to).
pub fn remove_stale_temp_files_except(keep: &[PathBuf]) -> usize {
    remove_stale_temps_in(&std::env::temp_dir(), process_alive, keep)
}

pub(crate) fn remove_stale_temps_in(
    dir: &Path,
    alive: impl Fn(u32) -> bool,
    keep: &[PathBuf],
) -> usize {
    let same = |a: &Path, b: &Path| {
        a == b
            || matches!(
                (fs::canonicalize(a), fs::canonicalize(b)),
                (Ok(x), Ok(y)) if x == y
            )
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let me = std::process::id();
    let mut removed = 0;
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(pid) = name.to_str().and_then(temp_file_pid) else {
            continue;
        };
        // Regular files only (never follow a link elsewhere).
        if pid == me || !e.file_type().is_ok_and(|t| t.is_file()) || alive(pid) {
            continue;
        }
        if keep.iter().any(|k| same(k, &e.path())) {
            continue;
        }
        if fs::remove_file(e.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Whether process `pid` may still be running (true when unsure).
#[cfg(windows)]
pub(crate) fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_INVALID_PARAMETER, STILL_ACTIVE,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: plain Win32 calls; the handle is closed before returning.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            // No such process. Any other failure (access denied: another
            // user's process) means it exists.
            return GetLastError() != ERROR_INVALID_PARAMETER;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code);
        CloseHandle(h);
        ok == 0 || code == STILL_ACTIVE as u32
    }
}

/// Whether process `pid` may still be running (true when unsure).
#[cfg(unix)]
pub(crate) fn process_alive(pid: u32) -> bool {
    let Ok(p) = libc::pid_t::try_from(pid) else {
        return true;
    };
    if p <= 0 {
        return true;
    }
    // SAFETY: signal 0 only checks that the process exists.
    if unsafe { libc::kill(p, 0) } == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(not(any(windows, unix)))]
pub(crate) fn process_alive(_pid: u32) -> bool {
    true
}

#[cfg(test)]
mod tests {
    #[test]
    fn replace_file_with_gate_can_refuse_at_the_last_moment() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("myedit-gate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.bin");
        std::fs::write(&f, b"old").unwrap();
        let r = replace_file_with_gate(
            &f,
            |w| w.write_all(b"new"),
            || Err(io::Error::other("abierto en una pestaña")),
        );
        assert!(r.is_err());
        assert_eq!(std::fs::read(&f).unwrap(), b"old");
        // No temp file left behind.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        replace_file_with_gate(&f, |w| w.write_all(b"new"), || Ok(())).unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), b"new");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replace_file_with_keeps_original_on_error() {
        let d = std::env::temp_dir().join(format!("myedit-replace-{}", std::process::id()));
        let _ = fs::create_dir_all(&d);
        let p = d.join("a.txt");
        fs::write(&p, "old").unwrap();
        super::replace_file_with(&p, |f| {
            use std::io::Write;
            f.write_all(b"new content")
        })
        .unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "new content");
        let r = super::replace_file_with(&p, |_| Err(io::Error::other("boom")));
        assert!(r.is_err());
        assert_eq!(fs::read_to_string(&p).unwrap(), "new content");
        // No temp file is left behind.
        assert_eq!(fs::read_dir(&d).unwrap().count(), 1);
        let _ = fs::remove_dir_all(&d);
    }

    use super::*;

    #[cfg(windows)]
    #[test]
    fn volume_roots() {
        assert_eq!(
            volume_root(Path::new(r"C:\x\y.txt")),
            Some(VolumeRoot::Drive(b'C'))
        );
        assert_eq!(
            volume_root(Path::new(r"d:\y.txt")),
            Some(VolumeRoot::Drive(b'D'))
        );
        assert_eq!(
            volume_root(Path::new(r"\\?\E:\y.txt")),
            Some(VolumeRoot::Drive(b'E'))
        );
        assert_eq!(
            volume_root(Path::new(r"\\srv\share\a.txt")),
            Some(VolumeRoot::Unc)
        );
        assert_eq!(
            volume_root(Path::new(r"\\?\UNC\srv\share\a.txt")),
            Some(VolumeRoot::Unc)
        );
        assert!(
            volume_root(Path::new("relative.txt")).is_some(),
            "made absolute against the cwd"
        );
        assert!(
            needs_local_copy(Path::new(r"\\srv\share\a.txt")),
            "UNC paths count as remote"
        );
    }

    #[test]
    fn drive_types() {
        // DRIVE_UNKNOWN, NO_ROOT_DIR, REMOVABLE, FIXED, REMOTE, CDROM, RAMDISK
        let expect = [false, false, true, false, true, true, false];
        for (kind, &want) in expect.iter().enumerate() {
            assert_eq!(drive_type_needs_copy(kind as u32), want, "type {kind}");
        }
    }

    /// A mapped temp file of `len` pseudo-random bytes.
    #[cfg(any(windows, target_os = "linux"))]
    fn mapped(len: usize, name: &str) -> (Source, Vec<u8>, PathBuf) {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let data: Vec<u8> = (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        let p = std::env::temp_dir().join(format!("myedit-direct-{name}-{}", std::process::id()));
        fs::write(&p, &data).unwrap();
        let (f, _) = open_shared(&p).unwrap();
        (Source::map(f, Some(p.clone()), true).unwrap(), data, p)
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn direct_reads_match_the_mapping_at_any_alignment() {
        // Not a multiple of the sector size: the last block is partial.
        let len = 3 * (1 << 20) + 4096 * 3 + 777;
        let (src, data, _p) = mapped(len, "align");
        assert!(!src.has_direct());
        src.enable_direct();
        assert!(src.has_direct());
        let mut buf = AlignedBuf::new();
        let mut cases = vec![
            (0, 1),
            (0, 4096),
            (1, 4095),
            (4095, 2),
            (4096, 4096),
            (0, len),
            (len - 1, 1),
            (len - 777, 777),
            (len - 778, 778),
            (len - 5000, 5000),
            ((1 << 20) - 3, (1 << 20) + 9),
            (12345, 2 * (1 << 20) + 54321),
        ];
        let mut x = 7u64;
        for _ in 0..200 {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let off = (x >> 20) as usize % len;
            let n = 1 + (x >> 40) as usize % (len - off).min(3 << 20);
            cases.push((off, n));
        }
        for (off, n) in cases {
            let got = src.read_direct(off as u64, n, &mut buf).unwrap();
            assert!(got == &data[off..off + n], "read {off}+{n}");
        }
        // Past the end: refused, never a short read.
        assert!(src.read_direct(len as u64 - 1, 2, &mut buf).is_err());
        assert!(src.read_direct(len as u64, 1, &mut buf).is_err());
        // With a hidden prefix (BOM): offsets are relative to `bytes()`.
        let src = src.with_start(3);
        assert!(src.has_direct());
        let got = src.read_direct(0, 10_000, &mut buf).unwrap();
        assert_eq!(got, &data[3..10_003]);
        let got = src
            .read_direct((len - 3 - 10) as u64, 10, &mut buf)
            .unwrap();
        assert_eq!(got, &data[len - 10..]);
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn concurrent_direct_reads() {
        let len = 9 << 20;
        let (src, data, _p) = mapped(len, "concurrent");
        src.enable_direct();
        std::thread::scope(|s| {
            for t in 0..8u64 {
                let (src, data) = (&src, &data);
                s.spawn(move || {
                    let mut buf = AlignedBuf::new();
                    for k in 0..40u64 {
                        let off = ((t * 977 + k * 104_729) * 4099) as usize % (len - 1);
                        let n = (1 + (k as usize * 65_537) % (2 << 20)).min(len - off);
                        let got = src.read_direct(off as u64, n, &mut buf).unwrap();
                        assert!(got == &data[off..off + n], "thread {t}: {off}+{n}");
                    }
                });
            }
        });
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn direct_handle_allows_renaming_over_the_file() {
        let (src, _data, p) = mapped(1 << 20, "rename");
        src.enable_direct();
        let other = p.with_extension("new");
        fs::write(&other, b"replacement").unwrap();
        rename_with_retry(&other, &p).unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"replacement");
        // The open handles still read the replaced (now unlinked) content.
        let mut buf = AlignedBuf::new();
        assert_eq!(src.read_direct(0, 10, &mut buf).unwrap().len(), 10);
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn owned_sources_never_read_direct() {
        let s = Source::from_vec(vec![1, 2, 3]);
        s.enable_direct();
        assert!(!s.has_direct());
        assert!(s.read_direct(0, 1, &mut AlignedBuf::new()).is_err());
    }

    #[test]
    fn save_targets_follow_symlinks() {
        let d = std::env::temp_dir().join(format!("myedit-links-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("sub")).unwrap();
        let real = d.join("sub").join("real.txt");
        fs::write(&real, b"x").unwrap();
        // Plain and missing files are returned as they are.
        assert_eq!(resolve_save_target(&real).unwrap(), real);
        assert_eq!(
            resolve_save_target(&d.join("new.txt")).unwrap(),
            d.join("new.txt")
        );
        #[cfg(unix)]
        let link = |to: &Path, at: &Path| std::os::unix::fs::symlink(to, at);
        #[cfg(windows)]
        let link = |to: &Path, at: &Path| std::os::windows::fs::symlink_file(to, at);
        // Windows needs developer mode / the privilege to create symlinks.
        if link(&real, &d.join("abs.txt")).is_ok() {
            assert_eq!(resolve_save_target(&d.join("abs.txt")).unwrap(), real);
            link(Path::new("sub/real.txt"), &d.join("rel.txt")).unwrap();
            let r = resolve_save_target(&d.join("rel.txt")).unwrap();
            assert_eq!(
                fs::canonicalize(r).unwrap(),
                fs::canonicalize(&real).unwrap()
            );
            link(&d.join("rel.txt"), &d.join("chain.txt")).unwrap();
            let r = resolve_save_target(&d.join("chain.txt")).unwrap();
            assert_eq!(
                fs::canonicalize(r).unwrap(),
                fs::canonicalize(&real).unwrap()
            );
            link(&d.join("missing.txt"), &d.join("dangling.txt")).unwrap();
            let e = resolve_save_target(&d.join("dangling.txt")).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::NotFound);
            assert!(e.to_string().contains("no existe"), "{e}");
            link(&d.join("loop2.txt"), &d.join("loop1.txt")).unwrap();
            link(&d.join("loop1.txt"), &d.join("loop2.txt")).unwrap();
            assert!(resolve_save_target(&d.join("loop1.txt")).is_err());
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn identity_and_links() {
        let d = std::env::temp_dir().join(format!("myedit-ident-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let (a, b, c) = (d.join("a"), d.join("b"), d.join("c"));
        fs::write(&a, b"1").unwrap();
        fs::write(&c, b"1").unwrap();
        let ia = identify(&a).unwrap();
        assert_eq!(ia.links, 1);
        assert_eq!(identify_file(&File::open(&a).unwrap()), Some(ia));
        assert_ne!(identify(&c).unwrap().id, ia.id);
        fs::hard_link(&a, &b).unwrap();
        assert_eq!(identify(&a).unwrap().links, 2);
        assert_eq!(identify(&b).unwrap().id, ia.id);
        assert!(identify(&d.join("none")).is_none());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn in_place_copy_keeps_the_file_and_trims_it() {
        let d = std::env::temp_dir().join(format!("myedit-inplace-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let (from, to, link) = (d.join("from"), d.join("to"), d.join("link"));
        fs::write(&from, b"short").unwrap();
        fs::write(&to, b"a much longer old content").unwrap();
        fs::hard_link(&to, &link).unwrap();
        let before = identify(&to).unwrap();
        let p = AtomicU64::new(0);
        assert_eq!(copy_in_place(&from, &to, &p).unwrap(), 5);
        assert_eq!(fs::read(&to).unwrap(), b"short");
        assert_eq!(fs::read(&link).unwrap(), b"short", "hard link kept");
        assert_eq!(identify(&to).unwrap(), before);
        assert!(copy_in_place(&from, &d.join("missing"), &p).is_err());
        assert!(!d.join("missing").exists(), "never creates the target");
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn shrunk_files_are_reported_as_damaged() {
        let len = 4 << 20;
        let (src, _data, p) = mapped(len, "damaged");
        src.enable_direct();
        assert!(!src.damaged());
        let mut buf = AlignedBuf::new();
        assert!(src.read_direct(0, 4096, &mut buf).is_ok());
        assert!(!src.damaged());
        #[cfg(unix)]
        {
            fs::OpenOptions::new()
                .write(true)
                .open(&p)
                .unwrap()
                .set_len(1 << 20)
                .unwrap();
            assert!(src.damaged(), "the handle sees the shorter file");
            // An unbuffered read past the new end also records it.
            assert!(src.read_direct(2 << 20, 4096, &mut buf).is_err());
            assert!(src.short_read.load(Ordering::Relaxed));
        }
        #[cfg(windows)]
        let _ = p;
        assert!(!Source::from_vec(vec![1]).damaged());
    }

    #[test]
    fn temp_names_are_short() {
        let t = TempFile::create_in(&std::env::temp_dir(), 0).unwrap();
        let name = t.path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with(".myedit-") && name.ends_with(".tmp"),
            "{name}"
        );
        assert!(name.len() < 40, "{name}");
        assert_eq!(temp_file_pid(&name), Some(std::process::id()));
    }

    /// A pid that was running a moment ago and no longer is.
    fn dead_pid() -> u32 {
        #[cfg(windows)]
        let mut c = std::process::Command::new("cmd");
        #[cfg(windows)]
        c.args(["/C", "exit"]);
        #[cfg(not(windows))]
        let mut c = std::process::Command::new("true");
        let mut child = c.spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        drop(child);
        pid
    }

    #[test]
    fn process_liveness() {
        assert!(process_alive(std::process::id()));
        assert!(!process_alive(dead_pid()));
    }

    /// Startup cleanup deletes the temp files of processes that are gone
    /// (a crash) and never those of a live process or unrelated files.
    #[test]
    fn stale_temp_files_of_dead_processes_are_removed() {
        let d = std::env::temp_dir().join(format!("myedit-stale-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let me = std::process::id();
        let dead = dead_pid();
        // A live process that is not this one: a running child.
        #[cfg(windows)]
        let mut live = std::process::Command::new("cmd")
            .args(["/C", "ping -n 30 127.0.0.1 >NUL"])
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let mut live = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let other = live.id();
        let files = [
            (format!(".myedit-{dead}-0.tmp"), false),
            (format!(".myedit-{dead}-17.tmp"), false),
            (format!(".myedit-{me}-0.tmp"), true),
            (format!(".myedit-{other}-3.tmp"), true),
            (format!(".myedit-{dead}-x.tmp"), true),
            (format!("myedit-{dead}-0.tmp"), true),
            (format!(".myedit-{dead}-0.tmp.bak"), true),
            ("notes.txt".to_string(), true),
        ];
        for (f, _) in &files {
            fs::write(d.join(f), b"x").unwrap();
        }
        // A directory with a stale-looking name is not a temp file.
        fs::create_dir(d.join(format!(".myedit-{dead}-99.tmp"))).unwrap();
        assert_eq!(remove_stale_temps_in(&d, process_alive, &[]), 2);
        for (f, kept) in &files {
            assert_eq!(d.join(f).exists(), *kept, "{f}");
        }
        assert!(d.join(format!(".myedit-{dead}-99.tmp")).is_dir());
        // When liveness is unknown (reported alive) nothing is deleted.
        fs::write(d.join(format!(".myedit-{dead}-1.tmp")), b"x").unwrap();
        assert_eq!(remove_stale_temps_in(&d, |_| true, &[]), 0);
        // A staged file a recovery refers to is kept.
        let keep = d.join(format!(".myedit-{dead}-1.tmp"));
        assert_eq!(
            remove_stale_temps_in(&d, |p| p != dead, std::slice::from_ref(&keep)),
            0
        );
        assert!(keep.exists());
        let _ = live.kill();
        let _ = live.wait();
        let _ = fs::remove_dir_all(&d);
    }
}
