//! Unbuffered ("direct") reads for bulk sequential passes over files larger
//! than RAM.
//!
//! Scanning a mapped file page-faults every page into the process working
//! set and the system file cache: on a file bigger than RAM that evicts
//! every other program and reads at page-fault speed (~1–2 GB/s). Bulk
//! passes (indexing, search, replace planning, saving, JSON scans) instead
//! read the file with `FILE_FLAG_NO_BUFFERING` into a small set of aligned
//! buffers owned by the scanning threads: nothing is cached, memory stays
//! bounded and the disk runs at its sequential speed (each read is split
//! into a few concurrent overlapped requests, and parallel scans add one
//! queue slot per worker). Random access (rendering, carets) keeps using
//! the mapping, which only faults in the few pages that are displayed.
//!
//! Large saves (and the temp files of transcoding and local copies) are
//! written the same way by [`DirectWriter`], so they do not fill the cache
//! with gigabytes of dirty pages either.

use std::alloc::{self, Layout};
use std::fs::File;
use std::io;
use std::ptr::NonNull;

/// Policy for bulk reads of a mapped file (the "Lectura de archivos
/// grandes" setting).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ReadMode {
    /// Unbuffered reads when the file does not comfortably fit in RAM
    /// (see [`wants_direct`]), cached reads otherwise.
    #[default]
    Auto,
    /// Always read through the mapping / system cache (repeated searches
    /// of a file that fits in RAM run from memory).
    Cached,
    /// Always use unbuffered reads for bulk passes.
    Uncached,
}

/// Files below this size always use cached reads in [`ReadMode::Auto`].
const AUTO_MIN: u64 = 256 << 20;

/// In [`ReadMode::Auto`], when the memory status is unknown, files of at
/// least this size use unbuffered reads.
const AUTO_UNKNOWN_MEM: u64 = 8 << 30;

/// Physical memory: total and currently available bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MemStatus {
    pub total: u64,
    pub avail: u64,
}

/// Whether bulk passes over a `len`-byte file should bypass the cache: in
/// `Auto`, when the file is at least 40 % of physical RAM or 60 % of the
/// memory currently available (it would not stay cached and would evict
/// other programs), or 8 GB when the memory status is unknown.
pub(crate) fn wants_direct(mode: ReadMode, len: u64, mem: Option<MemStatus>) -> bool {
    match mode {
        ReadMode::Cached => false,
        ReadMode::Uncached => len > 0,
        ReadMode::Auto => match mem {
            Some(m) if len >= AUTO_MIN => {
                len as f64 >= m.total as f64 * 0.4 || len as f64 >= m.avail as f64 * 0.6
            }
            Some(_) => false,
            None => len >= AUTO_UNKNOWN_MEM,
        },
    }
}

#[cfg(windows)]
pub(crate) fn memory_status() -> Option<MemStatus> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: `s` is a properly sized MEMORYSTATUSEX with dwLength set.
    unsafe {
        let mut s: MEMORYSTATUSEX = std::mem::zeroed();
        s.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        (GlobalMemoryStatusEx(&mut s) != 0).then_some(MemStatus {
            total: s.ullTotalPhys,
            avail: s.ullAvailPhys,
        })
    }
}

#[cfg(target_os = "linux")]
pub(crate) use unix::memory_status;

#[cfg(not(any(windows, target_os = "linux")))]
pub(crate) fn memory_status() -> Option<MemStatus> {
    None
}

/// Minimum alignment of unbuffered I/O: offsets, lengths and buffer
/// addresses are multiples of the volume's sector size, queried per file
/// (see `sector_align`) and never below this.
pub(crate) const ALIGN: usize = 4096;

/// Largest sector alignment accepted from the volume (anything above, or
/// not a power of two, is ignored).
const MAX_ALIGN: usize = 64 << 10;

/// Alignment for unbuffered I/O given the sector sizes a volume reports:
/// the largest valid one, at least [`ALIGN`].
#[cfg_attr(not(windows), allow(dead_code))]
fn pick_align(sizes: &[u32]) -> usize {
    sizes
        .iter()
        .map(|&s| s as usize)
        .filter(|s| s.is_power_of_two() && *s <= MAX_ALIGN)
        .fold(ALIGN, usize::max)
}

/// A growable heap buffer aligned to at least [`ALIGN`] (its contents are
/// not kept when it grows).
pub(crate) struct AlignedBuf {
    ptr: NonNull<u8>,
    cap: usize,
    align: usize,
}

// SAFETY: the buffer is uniquely owned heap memory.
unsafe impl Send for AlignedBuf {}
// SAFETY: shared access only hands out `&[u8]`.
unsafe impl Sync for AlignedBuf {}

impl AlignedBuf {
    pub(crate) const fn new() -> AlignedBuf {
        AlignedBuf {
            ptr: NonNull::dangling(),
            cap: 0,
            align: ALIGN,
        }
    }

    /// Makes room for at least `n` bytes (discarding the contents).
    #[cfg(test)]
    pub(crate) fn reserve(&mut self, n: usize) {
        self.reserve_aligned(n, ALIGN);
    }

    /// Makes room for at least `n` bytes at an address aligned to `align`
    /// (a power of two; discarding the contents).
    pub(crate) fn reserve_aligned(&mut self, n: usize, align: usize) {
        let align = align.max(ALIGN);
        if n <= self.cap && align <= self.align {
            return;
        }
        self.release();
        let cap = n.max(1).next_multiple_of(align);
        let layout = Layout::from_size_align(cap, align).expect("buffer layout");
        // SAFETY: `cap > 0`.
        let p = unsafe { alloc::alloc(layout) };
        self.ptr = NonNull::new(p).unwrap_or_else(|| alloc::handle_alloc_error(layout));
        self.cap = cap;
        self.align = align;
    }

    /// Frees the buffer if it holds more than `limit` bytes (long-lived
    /// owners keep small buffers only).
    pub(crate) fn shrink_to(&mut self, limit: usize) {
        if self.cap > limit {
            self.release();
        }
    }

    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.cap
    }

    fn release(&mut self) {
        if self.cap > 0 {
            // SAFETY: allocated in `reserve_aligned` with exactly this layout.
            unsafe {
                alloc::dealloc(
                    self.ptr.as_ptr(),
                    Layout::from_size_align_unchecked(self.cap, self.align),
                )
            };
            self.ptr = NonNull::dangling();
            self.cap = 0;
            self.align = ALIGN;
        }
    }

    /// Bytes `start..start + len` of the buffer, which a successful read
    /// (or [`AlignedBuf::slice_mut`]) filled.
    fn slice(&self, start: usize, len: usize) -> &[u8] {
        assert!(start + len <= self.cap);
        // SAFETY: in bounds (checked) and initialized by the read / writer.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr().add(start), len) }
    }

    /// Mutable bytes `start..start + len` (zeroed on first use by callers
    /// that read them back).
    #[cfg_attr(not(windows), allow(dead_code))]
    fn slice_mut(&mut self, start: usize, len: usize) -> &mut [u8] {
        assert!(start + len <= self.cap);
        // SAFETY: in bounds (checked); `u8` has no invalid bit patterns and
        // callers only write before reading.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr().add(start), len) }
    }
}

impl Default for AlignedBuf {
    fn default() -> Self {
        AlignedBuf::new()
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        self.release();
    }
}

/// Largest single direct read (callers split bigger ranges). Each read is
/// one request: parallel scans keep several in flight (one per worker),
/// which measured faster than splitting every read into concurrent parts.
pub(crate) const MAX_READ: usize = 256 << 20;

/// Smallest request a read is split into when the system is short of
/// resources for a big one (see `is_transient`).
#[cfg_attr(not(windows), allow(dead_code))]
const MIN_RETRY_PIECE: usize = 64 << 10;

/// Errors after which a big unbuffered read is retried in smaller pieces
/// (the system could not lock that many pages right now) instead of
/// disabling unbuffered reads for good.
#[cfg_attr(not(windows), allow(dead_code))]
fn is_transient(e: &io::Error) -> bool {
    const ERROR_NOT_ENOUGH_MEMORY: i32 = 8;
    const ERROR_OUTOFMEMORY: i32 = 14;
    const ERROR_NO_SYSTEM_RESOURCES: i32 = 1450;
    const ERROR_WORKING_SET_QUOTA: i32 = 1453;
    matches!(
        e.raw_os_error(),
        Some(
            ERROR_NOT_ENOUGH_MEMORY
                | ERROR_OUTOFMEMORY
                | ERROR_NO_SYSTEM_RESOURCES
                | ERROR_WORKING_SET_QUOTA
        )
    )
}

/// Errors meaning unbuffered I/O cannot work on this file at all (sector
/// alignment not supported, invalid request): unbuffered reads are then
/// disabled and bulk passes stay on the mapping.
#[cfg_attr(not(windows), allow(dead_code))]
fn is_fatal(e: &io::Error) -> bool {
    const ERROR_INVALID_FUNCTION: i32 = 1;
    const ERROR_NOT_SUPPORTED: i32 = 50;
    const ERROR_INVALID_PARAMETER: i32 = 87;
    const ERROR_OFFSET_ALIGNMENT_VIOLATION: i32 = 327;
    const ERROR_INVALID_USER_BUFFER: i32 = 1784;
    matches!(
        e.raw_os_error(),
        Some(
            ERROR_INVALID_FUNCTION
                | ERROR_NOT_SUPPORTED
                | ERROR_INVALID_PARAMETER
                | ERROR_OFFSET_ALIGNMENT_VIOLATION
                | ERROR_INVALID_USER_BUFFER
        )
    )
}

/// Test-only fault injection for unbuffered reads (per thread).
#[cfg(test)]
pub(crate) mod fault {
    use std::cell::RefCell;

    thread_local! {
        static FAIL: RefCell<Vec<i32>> = const { RefCell::new(Vec::new()) };
        static SIZES: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
    }

    /// The next requests on this thread fail with these OS error codes, in
    /// order (0 = let that request through).
    pub(crate) fn fail_next_reads(codes: &[i32]) {
        FAIL.with(|f| *f.borrow_mut() = codes.iter().rev().copied().collect());
    }

    pub(crate) fn take() -> Option<i32> {
        FAIL.with(|f| f.borrow_mut().pop()).filter(|&c| c != 0)
    }

    pub(crate) fn record(n: usize) {
        SIZES.with(|s| s.borrow_mut().push(n));
    }

    /// Sizes of the requests issued on this thread since the last call.
    pub(crate) fn take_sizes() -> Vec<usize> {
        SIZES.with(|s| std::mem::take(&mut *s.borrow_mut()))
    }
}

#[cfg(windows)]
pub(crate) use win::{Direct, DirectWriter};

#[cfg(windows)]
mod win {
    use super::*;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::thread::JoinHandle;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE,
        INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FileEndOfFileInfo, FileStorageInfo, GetFileInformationByHandleEx, ReOpenFile, ReadFile,
        SetFileInformationByHandle, WriteFile, FILE_END_OF_FILE_INFO, FILE_FLAG_NO_BUFFERING,
        FILE_FLAG_OVERLAPPED, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FILE_STORAGE_INFO,
    };
    use windows_sys::Win32::System::Threading::CreateEventW;
    use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};

    /// Sector alignment for unbuffered I/O on the volume of `h`.
    fn sector_align(h: HANDLE) -> usize {
        // SAFETY: `info` is a properly sized FILE_STORAGE_INFO.
        unsafe {
            let mut info: FILE_STORAGE_INFO = std::mem::zeroed();
            if GetFileInformationByHandleEx(
                h,
                FileStorageInfo,
                (&mut info as *mut FILE_STORAGE_INFO).cast(),
                std::mem::size_of::<FILE_STORAGE_INFO>() as u32,
            ) == 0
            {
                return ALIGN;
            }
            pick_align(&[
                info.LogicalBytesPerSector,
                info.PhysicalBytesPerSectorForPerformance,
                info.FileSystemEffectivePhysicalBytesPerSectorForAtomicity,
            ])
        }
    }

    /// A second handle to the file of `f` with `access`, `share` and
    /// unbuffered `flags`. ReOpenFile keeps the identity of the file even if
    /// it was renamed meanwhile.
    fn reopen(f: &File, access: u32, share: u32, flags: u32) -> io::Result<OwnedHandle> {
        // SAFETY: `f` is a valid open file handle.
        let h = unsafe { ReOpenFile(f.as_raw_handle() as HANDLE, access, share, flags) };
        if h == INVALID_HANDLE_VALUE || h.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `h` is a new handle we own.
        Ok(unsafe { OwnedHandle::from_raw_handle(h as _) })
    }

    /// An unbuffered, overlapped handle to the same file (any number of
    /// threads may read through it concurrently).
    pub(crate) struct Direct {
        handle: OwnedHandle,
        /// Set after a read failed in a way unbuffered I/O cannot recover
        /// from (alignment not supported): further reads fail fast and
        /// callers stay on the mapping.
        broken: AtomicBool,
        /// Sector alignment of offsets, lengths and buffers.
        align: usize,
    }

    impl Direct {
        /// Opens the unbuffered handle. Sharing matches `open_shared`;
        /// `share_write` must be set when the file is a temp file we still
        /// hold open for writing ourselves (otherwise the reopen fails with
        /// a sharing violation).
        pub(crate) fn open(f: &File, share_write: bool) -> io::Result<Direct> {
            let share = FILE_SHARE_READ
                | FILE_SHARE_DELETE
                | if share_write { FILE_SHARE_WRITE } else { 0 };
            let handle = reopen(
                f,
                GENERIC_READ,
                share,
                FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED,
            )?;
            let align = sector_align(handle.as_raw_handle() as HANDLE);
            Ok(Direct {
                handle,
                broken: AtomicBool::new(false),
                align,
            })
        }

        #[cfg(test)]
        pub(crate) fn is_broken(&self) -> bool {
            self.broken.load(Ordering::Relaxed)
        }

        /// Reads bytes `abs..abs + len` of a file of `total` bytes into `buf`.
        pub(crate) fn read<'b>(
            &self,
            abs: u64,
            len: usize,
            total: u64,
            buf: &'b mut AlignedBuf,
        ) -> io::Result<&'b [u8]> {
            if self.broken.load(Ordering::Relaxed) || len > MAX_READ {
                return Err(io::Error::from(io::ErrorKind::Unsupported));
            }
            let a = self.align as u64;
            let a0 = abs / a * a;
            let end = abs + len as u64;
            let a1 = end.next_multiple_of(a).min(total.next_multiple_of(a));
            let need = (a1 - a0) as usize;
            buf.reserve_aligned(need, self.align);
            let r = self.read_span(a0, need, buf);
            match r {
                Ok(got) if got as u64 >= end - a0 => Ok(buf.slice((abs - a0) as usize, len)),
                Ok(_) => Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
                Err(e) => {
                    if is_fatal(&e) {
                        self.broken.store(true, Ordering::Relaxed);
                    }
                    Err(e)
                }
            }
        }

        /// Reads `need` bytes at the aligned offset `a0` into `buf`; after a
        /// transient resource error the span is read again in smaller
        /// requests. Returns the number of bytes read (fewer at the end of
        /// the file).
        fn read_span(&self, a0: u64, need: usize, buf: &mut AlignedBuf) -> io::Result<usize> {
            match self.read_at(a0, 0, need, buf) {
                Err(e) if is_transient(&e) && need > MIN_RETRY_PIECE => {
                    self.read_pieces(a0, need, buf)
                }
                r => r,
            }
        }

        fn read_pieces(&self, a0: u64, need: usize, buf: &mut AlignedBuf) -> io::Result<usize> {
            let floor = MIN_RETRY_PIECE.max(self.align);
            let mut piece = (need / 2 / self.align * self.align).max(floor);
            let mut done = 0usize;
            while done < need {
                let n = piece.min(need - done);
                match self.read_at(a0 + done as u64, done, n, buf) {
                    Ok(got) => {
                        done += got;
                        if got < n {
                            break;
                        }
                    }
                    Err(e) if is_transient(&e) && piece > floor => {
                        piece = (piece / 2 / self.align * self.align).max(floor);
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(done)
        }

        /// One request: `n` bytes at the aligned offset `off` into
        /// `buf[at..]`, waiting for completion.
        fn read_at(
            &self,
            off: u64,
            at: usize,
            n: usize,
            buf: &mut AlignedBuf,
        ) -> io::Result<usize> {
            #[cfg(test)]
            {
                fault::record(n);
                if let Some(code) = fault::take() {
                    return Err(io::Error::from_raw_os_error(code));
                }
            }
            let dst = buf.slice_mut(at, n).as_mut_ptr();
            let h = self.handle.as_raw_handle() as HANDLE;
            // SAFETY: a zeroed OVERLAPPED is valid; the event is manual reset
            // and unnamed.
            let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
            ov.hEvent = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
            if ov.hEvent.is_null() {
                return Err(io::Error::last_os_error());
            }
            ov.Anonymous.Anonymous.Offset = off as u32;
            ov.Anonymous.Anonymous.OffsetHigh = (off >> 32) as u32;
            // SAFETY: `dst` points to at least `n` bytes of `buf` which, like
            // `ov`, stays alive until the request completes (waited for
            // below).
            let ok = unsafe { ReadFile(h, dst, n as u32, std::ptr::null_mut(), &mut ov) };
            // SAFETY: plain thread-local error query.
            let r = if ok == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
                Err(io::Error::last_os_error())
            } else {
                let mut got = 0u32;
                // SAFETY: waits for the request issued with `ov`.
                if unsafe { GetOverlappedResult(h, &ov, &mut got, 1) } != 0 {
                    Ok(got as usize)
                } else {
                    let e = io::Error::last_os_error();
                    // Reading at the end of the file: ERROR_HANDLE_EOF.
                    if e.raw_os_error() == Some(38) {
                        Ok(0)
                    } else {
                        Err(e)
                    }
                }
            };
            // SAFETY: event created above; no request is pending on it.
            unsafe { CloseHandle(ov.hEvent) };
            r
        }
    }

    /// Bytes per write request of [`DirectWriter`].
    const WRITE_BLOCK: usize = 16 << 20;
    /// Buffers in flight: one being filled, the others queued or being
    /// written by the writer thread.
    const WRITE_BUFFERS: usize = 3;

    type Job = (AlignedBuf, usize);

    /// Writes a file sequentially from its start with unbuffered I/O
    /// (`FILE_FLAG_NO_BUFFERING`): nothing goes through the system cache.
    /// Data is staged in sector-aligned blocks written by a background
    /// thread (so encoding overlaps the disk); [`DirectWriter::finish`] pads
    /// the last block to the sector size and trims the file to the bytes
    /// actually written.
    pub(crate) struct DirectWriter {
        tx: Option<mpsc::SyncSender<Job>>,
        back: mpsc::Receiver<AlignedBuf>,
        thread: Option<JoinHandle<io::Result<OwnedHandle>>>,
        cur: AlignedBuf,
        fill: usize,
        allocated: usize,
        len: u64,
        align: usize,
    }

    impl DirectWriter {
        /// Opens an unbuffered handle to `f` (an empty file we created and
        /// hold open for writing) and starts the writer thread.
        pub(crate) fn open(f: &File) -> io::Result<DirectWriter> {
            let handle = reopen(
                f,
                GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                FILE_FLAG_NO_BUFFERING,
            )?;
            let align = sector_align(handle.as_raw_handle() as HANDLE);
            let (tx, rx) = mpsc::sync_channel::<Job>(WRITE_BUFFERS - 1);
            let (back_tx, back) = mpsc::channel::<AlignedBuf>();
            let thread = std::thread::Builder::new()
                .name("myedit-write".into())
                .spawn(move || {
                    for (buf, n) in rx {
                        write_all(&handle, buf.slice(0, n))?;
                        let _ = back_tx.send(buf);
                    }
                    Ok(handle)
                })?;
            let mut cur = AlignedBuf::new();
            cur.reserve_aligned(WRITE_BLOCK, align);
            Ok(DirectWriter {
                tx: Some(tx),
                back,
                thread: Some(thread),
                cur,
                fill: 0,
                allocated: 1,
                len: 0,
                align,
            })
        }

        /// The writer thread stopped (a write failed): its error.
        fn failed(&mut self) -> io::Error {
            self.tx = None;
            match self.thread.take().map(|t| t.join()) {
                Some(Ok(Err(e))) => e,
                _ => io::Error::other("unbuffered writer stopped"),
            }
        }

        /// Queues the current block (`n` bytes, a multiple of the sector
        /// size) and takes a free buffer to fill next.
        fn submit(&mut self, n: usize) -> io::Result<()> {
            let next = match self.back.try_recv() {
                Ok(b) => b,
                Err(_) if self.allocated < WRITE_BUFFERS => {
                    self.allocated += 1;
                    let mut b = AlignedBuf::new();
                    b.reserve_aligned(WRITE_BLOCK, self.align);
                    b
                }
                Err(_) => match self.back.recv() {
                    Ok(b) => b,
                    Err(_) => return Err(self.failed()),
                },
            };
            let full = std::mem::replace(&mut self.cur, next);
            self.fill = 0;
            let sent = self.tx.as_ref().map(|tx| tx.send((full, n)));
            match sent {
                Some(Ok(())) => Ok(()),
                _ => Err(self.failed()),
            }
        }

        /// Writes the last (padded) block, waits for every write and trims
        /// the file to the bytes written. Returns that length.
        pub(crate) fn finish(mut self) -> io::Result<u64> {
            if self.fill > 0 {
                let n = self.fill.next_multiple_of(self.align);
                let fill = self.fill;
                self.cur.slice_mut(fill, n - fill).fill(0);
                self.submit(n)?;
            }
            self.tx = None;
            let handle = match self.thread.take().map(|t| t.join()) {
                Some(Ok(r)) => r?,
                _ => return Err(io::Error::other("unbuffered writer stopped")),
            };
            let info = FILE_END_OF_FILE_INFO {
                EndOfFile: self.len as i64,
            };
            // SAFETY: `info` is a valid FILE_END_OF_FILE_INFO for this call.
            let ok = unsafe {
                SetFileInformationByHandle(
                    handle.as_raw_handle() as HANDLE,
                    FileEndOfFileInfo,
                    (&info as *const FILE_END_OF_FILE_INFO).cast(),
                    std::mem::size_of::<FILE_END_OF_FILE_INFO>() as u32,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(self.len)
        }
    }

    impl io::Write for DirectWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            let mut rest = data;
            while !rest.is_empty() {
                let k = (WRITE_BLOCK - self.fill).min(rest.len());
                let fill = self.fill;
                self.cur.slice_mut(fill, k).copy_from_slice(&rest[..k]);
                self.fill += k;
                self.len += k as u64;
                rest = &rest[k..];
                if self.fill == WRITE_BLOCK {
                    self.submit(WRITE_BLOCK)?;
                }
            }
            Ok(data.len())
        }

        /// Data reaches the disk in whole blocks; see [`DirectWriter::finish`].
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Drop for DirectWriter {
        fn drop(&mut self) {
            // Wait for queued writes: they use buffers owned by the thread.
            self.tx = None;
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    /// Writes `data` (sector-aligned length) at the handle's position.
    fn write_all(h: &OwnedHandle, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let mut n = 0u32;
            // SAFETY: `data` is valid for `data.len()` bytes during the call
            // (synchronous handle).
            let ok = unsafe {
                WriteFile(
                    h.as_raw_handle() as HANDLE,
                    data.as_ptr(),
                    data.len() as u32,
                    &mut n,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            if n == 0 {
                return Err(io::Error::from(io::ErrorKind::WriteZero));
            }
            data = &data[n as usize..];
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
#[path = "direct_unix.rs"]
mod unix;

#[cfg(target_os = "linux")]
pub(crate) use unix::{Direct, DirectWriter};

/// Unbuffered reads are only implemented on Windows and Linux; elsewhere
/// bulk passes keep using the mapping.
#[cfg(not(any(windows, target_os = "linux")))]
pub(crate) struct Direct;

#[cfg(not(any(windows, target_os = "linux")))]
impl Direct {
    pub(crate) fn open(_f: &File, _share_write: bool) -> io::Result<Direct> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    pub(crate) fn read<'b>(
        &self,
        _abs: u64,
        _len: usize,
        _total: u64,
        _buf: &'b mut AlignedBuf,
    ) -> io::Result<&'b [u8]> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// Unbuffered writes are only implemented on Windows and Linux; elsewhere
/// writers use the cache.
#[cfg(not(any(windows, target_os = "linux")))]
pub(crate) struct DirectWriter;

#[cfg(not(any(windows, target_os = "linux")))]
impl DirectWriter {
    pub(crate) fn open(_f: &File) -> io::Result<DirectWriter> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    pub(crate) fn finish(self) -> io::Result<u64> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
impl io::Write for DirectWriter {
    fn write(&mut self, _data: &[u8]) -> io::Result<usize> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;

    #[test]
    fn policy() {
        let mem = Some(MemStatus {
            total: 16 * GB,
            avail: 10 * GB,
        });
        // Fits comfortably: cached.
        assert!(!wants_direct(ReadMode::Auto, 2 * GB, mem));
        // >= 40 % of RAM.
        assert!(wants_direct(ReadMode::Auto, 7 * GB, mem));
        assert!(wants_direct(ReadMode::Auto, 16 * GB, mem));
        // Below 40 % of RAM but >= 60 % of what is available now.
        let busy = Some(MemStatus {
            total: 16 * GB,
            avail: 4 * GB,
        });
        assert!(wants_direct(ReadMode::Auto, 3 * GB, busy));
        assert!(!wants_direct(ReadMode::Auto, 2 * GB, busy));
        // Small files never.
        let tiny = Some(MemStatus {
            total: 512 << 20,
            avail: 64 << 20,
        });
        assert!(!wants_direct(ReadMode::Auto, 100 << 20, tiny));
        // Unknown memory: only very large files.
        assert!(!wants_direct(ReadMode::Auto, 2 * GB, None));
        assert!(!wants_direct(ReadMode::Auto, 8 * GB - 1, None));
        assert!(wants_direct(ReadMode::Auto, 8 * GB, None));
        assert!(wants_direct(ReadMode::Auto, 64 * GB, None));
        // Forced modes.
        assert!(!wants_direct(ReadMode::Cached, 64 * GB, mem));
        assert!(wants_direct(ReadMode::Uncached, 10, mem));
        assert!(!wants_direct(ReadMode::Uncached, 0, mem));
    }

    #[test]
    fn aligned_buf_grows_aligned() {
        let mut b = AlignedBuf::new();
        for n in [1, 4095, 4097, 1 << 20, 3] {
            b.reserve(n);
            assert!(b.cap >= n && b.cap.is_multiple_of(ALIGN));
            assert_eq!(b.ptr.as_ptr() as usize % ALIGN, 0);
        }
        // A larger alignment reallocates even when the size fits.
        b.reserve_aligned(10, 16 << 10);
        assert_eq!(b.ptr.as_ptr() as usize % (16 << 10), 0);
        assert!(b.cap.is_multiple_of(16 << 10));
        b.shrink_to(1 << 20);
        assert_eq!(b.capacity(), 16 << 10);
        b.shrink_to(4096);
        assert_eq!(b.capacity(), 0);
    }

    #[test]
    fn sector_alignment_choice() {
        assert_eq!(pick_align(&[]), 4096);
        assert_eq!(pick_align(&[512, 512, 512]), 4096);
        assert_eq!(pick_align(&[512, 4096, 4096]), 4096);
        assert_eq!(pick_align(&[4096, 8192, 4096]), 8192);
        // Nonsense values are ignored.
        assert_eq!(pick_align(&[512, 3000, u32::MAX]), 4096);
        assert_eq!(pick_align(&[512, 1 << 20, 0]), 4096);
    }

    #[test]
    fn error_classes() {
        for c in [8, 14, 1450, 1453] {
            let e = io::Error::from_raw_os_error(c);
            assert!(is_transient(&e) && !is_fatal(&e), "{c}");
        }
        for c in [1, 50, 87, 327, 1784] {
            let e = io::Error::from_raw_os_error(c);
            assert!(is_fatal(&e) && !is_transient(&e), "{c}");
        }
        // A disk error is neither: that read fails, later ones are tried.
        let crc = io::Error::from_raw_os_error(23);
        assert!(!is_fatal(&crc) && !is_transient(&crc));
    }

    #[cfg(windows)]
    fn temp_file(name: &str, data: &[u8]) -> (std::path::PathBuf, File) {
        let p =
            std::env::temp_dir().join(format!("myedit-direct-unit-{name}-{}", std::process::id()));
        std::fs::write(&p, data).unwrap();
        let f = File::open(&p).unwrap();
        (p, f)
    }

    #[cfg(windows)]
    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 31 % 251) as u8).collect()
    }

    #[cfg(windows)]
    #[test]
    fn transient_errors_retry_in_smaller_pieces() {
        let data = pattern((3 << 20) + 1234);
        let (p, f) = temp_file("transient", &data);
        let d = Direct::open(&f, false).unwrap();
        let total = data.len() as u64;
        let mut buf = AlignedBuf::new();
        // The whole read fails once: retried in halves.
        fault::take_sizes();
        fault::fail_next_reads(&[1450]);
        let got = d.read(5, (3 << 20) - 10, total, &mut buf).unwrap();
        assert!(got == &data[5..(3 << 20) - 5]);
        let sizes = fault::take_sizes();
        assert!(
            sizes.len() >= 3 && sizes[1..].iter().all(|&n| n < sizes[0]),
            "{sizes:?}"
        );
        assert!(!d.is_broken());
        // Pieces keep failing: halved down to the minimum, then succeed.
        fault::fail_next_reads(&[1453, 1453, 1453, 1453, 1453, 1453]);
        let got = d.read(0, data.len(), total, &mut buf).unwrap();
        assert!(got == &data[..]);
        let sizes = fault::take_sizes();
        assert!(sizes.contains(&MIN_RETRY_PIECE), "{sizes:?}");
        assert!(!d.is_broken());
        // A disk error fails that read only.
        fault::fail_next_reads(&[23]);
        assert!(d.read(0, 100, total, &mut buf).is_err());
        assert!(!d.is_broken());
        assert!(d.read(0, 100, total, &mut buf).unwrap() == &data[..100]);
        // Resource errors that persist at the minimum size fail the read
        // without disabling unbuffered reads.
        fault::fail_next_reads(&[1450; 200]);
        assert!(d.read(0, 1 << 20, total, &mut buf).is_err());
        fault::fail_next_reads(&[]);
        assert!(!d.is_broken());
        assert!(d.read(4096, 10, total, &mut buf).unwrap() == &data[4096..4106]);
        // Invalid parameter (e.g. alignment): disabled for good.
        fault::fail_next_reads(&[87]);
        assert!(d.read(0, 100, total, &mut buf).is_err());
        assert!(d.is_broken());
        assert!(d.read(0, 100, total, &mut buf).is_err());
        drop((d, f));
        let _ = std::fs::remove_file(p);
    }

    #[cfg(windows)]
    #[test]
    fn unbuffered_writer_round_trips_odd_sizes() {
        use std::io::Write;
        let dir = std::env::temp_dir();
        for (i, len) in [
            0usize,
            1,
            4095,
            4096,
            4097,
            (16 << 20) - 1,
            16 << 20,
            (16 << 20) + 1,
            (48 << 20) + 4097,
        ]
        .into_iter()
        .enumerate()
        {
            let data = pattern(len);
            let p = dir.join(format!("myedit-dw-{}-{i}", std::process::id()));
            let f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&p)
                .unwrap();
            let mut w = DirectWriter::open(&f).unwrap();
            // Odd write sizes cross block boundaries.
            for c in data.chunks(1_000_003) {
                w.write_all(c).unwrap();
            }
            assert_eq!(w.finish().unwrap(), len as u64);
            f.sync_all().unwrap();
            drop(f);
            let back = std::fs::read(&p).unwrap();
            assert_eq!(back.len(), len, "size {len}");
            assert!(back == data, "content {len}");
            let _ = std::fs::remove_file(p);
        }
    }
}
