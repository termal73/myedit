//! Linux counterparts of the unbuffered I/O of `direct.rs` (included from
//! there as a child module, so it shares [`AlignedBuf`] and the policy).
//!
//! * Reads: a second descriptor opened with `O_DIRECT` through
//!   `/proc/self/fd` (same file even if it was renamed or unlinked since),
//!   aligned to the filesystem's direct-I/O alignment (`statx`
//!   `STATX_DIOALIGN`, at least 4096). Filesystems without `O_DIRECT`
//!   (tmpfs, some FUSE / network filesystems, overlayfs on old kernels)
//!   use plain `pread` followed by `posix_fadvise(POSIX_FADV_DONTNEED)` of
//!   the range just read, which drops those (clean) pages from the cache
//!   again: memory stays bounded either way.
//! * Writes: `O_DIRECT` blocks written by a background thread, the last one
//!   padded and the file trimmed with `ftruncate`; without `O_DIRECT`, plain
//!   writes whose dirty pages are pushed out with `sync_file_range` and then
//!   dropped with `POSIX_FADV_DONTNEED`, 64 MB at a time.
//! * Memory: `/proc/meminfo` (`MemTotal`, `MemAvailable`) capped by the
//!   cgroup (v2 `memory.max` / `memory.current`, v1 `memory.limit_in_bytes`
//!   / `memory.usage_in_bytes`) of every ancestor, as containers see it.

use super::*;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;

// ---------------------------------------------------------------- memory

pub(crate) fn memory_status() -> Option<MemStatus> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let mut s = parse_meminfo(&info)?;
    for (max, cur) in cgroup_limits() {
        s = cap(s, max, cur);
    }
    Some(s)
}

/// `MemTotal` and `MemAvailable` (kB in the file) in bytes.
pub(super) fn parse_meminfo(info: &str) -> Option<MemStatus> {
    let field = |name: &str| {
        info.lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
            .map(|kb| kb * 1024)
    };
    let total = field("MemTotal:")?;
    let avail = field("MemAvailable:").or_else(|| field("MemFree:"))?;
    Some(MemStatus { total, avail })
}

/// A cgroup with a memory limit `max` of which `cur` is in use.
pub(super) fn cap(s: MemStatus, max: u64, cur: u64) -> MemStatus {
    MemStatus {
        total: s.total.min(max),
        avail: s.avail.min(max.saturating_sub(cur)),
    }
}

/// (limit, usage) of every limited memory cgroup this process is in,
/// innermost first.
fn cgroup_limits() -> Vec<(u64, u64)> {
    let Ok(groups) = std::fs::read_to_string("/proc/self/cgroup") else {
        return Vec::new();
    };
    let read = |p: &std::path::Path| {
        std::fs::read_to_string(p)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
    };
    let mut out = Vec::new();
    for line in groups.lines() {
        let mut parts = line.splitn(3, ':');
        let (Some(_), Some(ctrl), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let (root, max, cur) = if ctrl.is_empty() {
            ("/sys/fs/cgroup", "memory.max", "memory.current")
        } else if ctrl.split(',').any(|c| c == "memory") {
            (
                "/sys/fs/cgroup/memory",
                "memory.limit_in_bytes",
                "memory.usage_in_bytes",
            )
        } else {
            continue;
        };
        let root = std::path::Path::new(root);
        let mut dir = root.join(path.trim_start_matches('/'));
        loop {
            // "max" (v2) or a huge number (v1) mean no limit.
            if let (Some(m), Some(c)) = (read(&dir.join(max)), read(&dir.join(cur))) {
                if m < 1 << 60 {
                    out.push((m, c));
                }
            }
            if dir == root || !dir.pop() || !dir.starts_with(root) {
                break;
            }
        }
    }
    out
}

// ------------------------------------------------------------ descriptors

/// A new descriptor for the file of `f` (through `/proc/self/fd`, so it is
/// the same file even after a rename) with `flags`.
fn reopen(f: &File, flags: libc::c_int) -> io::Result<OwnedFd> {
    let path = std::ffi::CString::new(format!("/proc/self/fd/{}", f.as_raw_fd()))
        .expect("no NUL in a /proc path");
    // SAFETY: `path` is NUL-terminated; the result is checked.
    let fd = unsafe { libc::open(path.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a new descriptor we own.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Direct-I/O alignment of `fd` (`statx` `STATX_DIOALIGN`, Linux 6.1+):
/// `Some(align)`, `None` when the filesystem says direct I/O is not
/// supported, 4096 when the kernel does not tell.
fn dio_align(fd: RawFd) -> Option<usize> {
    // SAFETY: `st` is a properly sized, zeroed statx buffer; an empty path
    // with AT_EMPTY_PATH queries `fd` itself.
    let mut st: libc::statx = unsafe { std::mem::zeroed() };
    let r = unsafe {
        libc::syscall(
            libc::SYS_statx,
            fd,
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            libc::STATX_DIOALIGN,
            &mut st as *mut libc::statx,
        )
    };
    if r != 0 || st.stx_mask & libc::STATX_DIOALIGN == 0 {
        return Some(ALIGN);
    }
    if st.stx_dio_offset_align == 0 {
        return None;
    }
    Some(pick_align(&[st.stx_dio_mem_align, st.stx_dio_offset_align]))
}

fn errno(e: &io::Error) -> i32 {
    e.raw_os_error().unwrap_or(0)
}

/// Out of memory for a big request: retried in smaller pieces.
fn is_transient(e: &io::Error) -> bool {
    errno(e) == libc::ENOMEM
}

/// Direct I/O refused for this file (alignment, filesystem): switch to
/// plain reads + cache dropping for good.
fn no_direct(e: &io::Error) -> bool {
    matches!(errno(e), libc::EINVAL | libc::EOPNOTSUPP)
}

/// `pread` of up to `n` bytes at `off` into `dst` (fewer only at the end of
/// the file).
fn pread_full(fd: RawFd, dst: &mut [u8], off: u64) -> io::Result<usize> {
    let mut done = 0;
    while done < dst.len() {
        // SAFETY: `dst[done..]` is valid writable memory of that length.
        let r = unsafe {
            libc::pread(
                fd,
                dst[done..].as_mut_ptr().cast(),
                dst.len() - done,
                (off + done as u64) as libc::off_t,
            )
        };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if r == 0 {
            break;
        }
        done += r as usize;
    }
    Ok(done)
}

fn pwrite_all(fd: RawFd, mut data: &[u8], mut off: u64) -> io::Result<()> {
    while !data.is_empty() {
        // SAFETY: `data` is valid for `data.len()` bytes.
        let r = unsafe { libc::pwrite(fd, data.as_ptr().cast(), data.len(), off as libc::off_t) };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if r == 0 {
            return Err(io::Error::from(io::ErrorKind::WriteZero));
        }
        data = &data[r as usize..];
        off += r as u64;
    }
    Ok(())
}

/// Drops the (clean) cached pages of `off..off + len`.
fn drop_cache(fd: RawFd, off: u64, len: u64) {
    // SAFETY: advisory call on a descriptor we own.
    unsafe {
        libc::posix_fadvise(
            fd,
            off as libc::off_t,
            len as libc::off_t,
            libc::POSIX_FADV_DONTNEED,
        );
    }
}

// ------------------------------------------------------------------ reads

/// Uncached reader of one file; any number of threads may read through it
/// concurrently (`pread`).
pub(crate) struct Direct {
    /// `O_DIRECT` descriptor, unless the filesystem refused it.
    direct: Option<OwnedFd>,
    /// Plain descriptor: reads followed by dropping the cache.
    plain: OwnedFd,
    /// Set once direct reads failed with "not supported": plain from then on.
    use_plain: AtomicBool,
    align: usize,
}

impl Direct {
    /// Opens the uncached reader (`share_write` only matters on Windows).
    pub(crate) fn open(f: &File, _share_write: bool) -> io::Result<Direct> {
        let plain = reopen(f, libc::O_RDONLY)?;
        // SAFETY: advisory call on a descriptor we own.
        unsafe { libc::posix_fadvise(plain.as_raw_fd(), 0, 0, libc::POSIX_FADV_SEQUENTIAL) };
        let (direct, align) = match dio_align(plain.as_raw_fd()) {
            None => (None, ALIGN),
            Some(align) => match reopen(f, libc::O_RDONLY | libc::O_DIRECT) {
                Ok(fd) => (Some(fd), align),
                Err(e) if no_direct(&e) => (None, ALIGN),
                Err(e) => return Err(e),
            },
        };
        let use_plain = AtomicBool::new(direct.is_none());
        Ok(Direct {
            direct,
            plain,
            use_plain,
            align,
        })
    }

    /// Whether reads bypass the cache with `O_DIRECT` (else plain reads that
    /// drop what they cached).
    #[cfg(test)]
    pub(crate) fn is_o_direct(&self) -> bool {
        !self.use_plain.load(Ordering::Relaxed)
    }

    /// Reads bytes `abs..abs + len` of a file of `total` bytes into `buf`.
    pub(crate) fn read<'b>(
        &self,
        abs: u64,
        len: usize,
        total: u64,
        buf: &'b mut AlignedBuf,
    ) -> io::Result<&'b [u8]> {
        if len > MAX_READ {
            return Err(io::Error::from(io::ErrorKind::Unsupported));
        }
        let a = self.align as u64;
        let a0 = abs / a * a;
        let end = abs + len as u64;
        let a1 = end.next_multiple_of(a).min(total.next_multiple_of(a));
        let need = (a1 - a0) as usize;
        buf.reserve_aligned(need, self.align);
        let got = self.read_span(a0, need, buf)?;
        if (got as u64) < end - a0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        Ok(buf.slice((abs - a0) as usize, len))
    }

    fn read_span(&self, a0: u64, need: usize, buf: &mut AlignedBuf) -> io::Result<usize> {
        match self.read_at(a0, 0, need, buf) {
            Err(e) if is_transient(&e) && need > MIN_RETRY_PIECE => self.read_pieces(a0, need, buf),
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

    /// One request: `n` bytes at the aligned offset `off` into `buf[at..]`.
    fn read_at(&self, off: u64, at: usize, n: usize, buf: &mut AlignedBuf) -> io::Result<usize> {
        let dst = buf.slice_mut(at, n);
        if let (false, Some(fd)) = (self.use_plain.load(Ordering::Relaxed), &self.direct) {
            #[cfg(test)]
            {
                fault::record(n);
                if let Some(code) = fault::take() {
                    let e = io::Error::from_raw_os_error(code);
                    if !no_direct(&e) {
                        return Err(e);
                    }
                    self.use_plain.store(true, Ordering::Relaxed);
                    return self.read_plain(off, dst);
                }
            }
            match pread_full(fd.as_raw_fd(), dst, off) {
                Err(e) if no_direct(&e) => self.use_plain.store(true, Ordering::Relaxed),
                r => return r,
            }
        }
        #[cfg(test)]
        if self.direct.is_none() {
            fault::record(n);
            if let Some(code) = fault::take() {
                let e = io::Error::from_raw_os_error(code);
                if !no_direct(&e) {
                    return Err(e);
                }
            }
        }
        self.read_plain(off, dst)
    }

    fn read_plain(&self, off: u64, dst: &mut [u8]) -> io::Result<usize> {
        let fd = self.plain.as_raw_fd();
        let r = pread_full(fd, dst, off);
        if let Ok(got) = r {
            drop_cache(fd, off, got as u64);
        }
        r
    }
}

// ----------------------------------------------------------------- writes

/// Bytes per write request.
const WRITE_BLOCK: usize = 16 << 20;
/// Buffers in flight: one being filled, the others queued or being written.
const WRITE_BUFFERS: usize = 3;
/// Without `O_DIRECT`: dirty data pushed out and dropped in steps of this.
const FLUSH_STEP: u64 = 64 << 20;

type Job = (AlignedBuf, usize);

/// Writes a file sequentially from its start without filling the page
/// cache (see the module docs); [`DirectWriter::finish`] trims the file to
/// the bytes actually written.
pub(crate) struct DirectWriter {
    tx: Option<mpsc::SyncSender<Job>>,
    back: mpsc::Receiver<AlignedBuf>,
    thread: Option<JoinHandle<io::Result<()>>>,
    plain: OwnedFd,
    cur: AlignedBuf,
    fill: usize,
    allocated: usize,
    len: u64,
    align: usize,
    o_direct: bool,
}

/// The writer thread's state: where the next block goes and which range
/// still has to be flushed out of the cache (plain mode).
struct Sink {
    direct: Option<OwnedFd>,
    plain: RawFd,
    off: u64,
    /// Start of the data not yet handed to writeback.
    unflushed: u64,
    /// Range handed to writeback, to wait for and drop next.
    in_flight: Option<(u64, u64)>,
}

impl Sink {
    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        if let Some(fd) = &self.direct {
            match pwrite_all(fd.as_raw_fd(), data, self.off) {
                Ok(()) => {
                    self.off += data.len() as u64;
                    return Ok(());
                }
                // Refused after all: the rest goes through the cache.
                Err(e) if no_direct(&e) && self.off == 0 => self.direct = None,
                Err(e) => return Err(e),
            }
        }
        pwrite_all(self.plain, data, self.off)?;
        self.off += data.len() as u64;
        if self.off - self.unflushed >= FLUSH_STEP {
            self.flush();
        }
        Ok(())
    }

    /// Starts writeback of the unflushed range, then waits for the previous
    /// one and drops it from the cache (so one step is always in flight).
    fn flush(&mut self) {
        use libc::{
            SYNC_FILE_RANGE_WAIT_AFTER as AFTER, SYNC_FILE_RANGE_WAIT_BEFORE as BEFORE,
            SYNC_FILE_RANGE_WRITE as WRITE,
        };
        let range = (self.unflushed, self.off - self.unflushed);
        if range.1 > 0 {
            // SAFETY: plain syscalls on a descriptor we own.
            unsafe { libc::sync_file_range(self.plain, range.0 as i64, range.1 as i64, WRITE) };
        }
        if let Some((o, n)) = self.in_flight.take() {
            // SAFETY: as above.
            unsafe {
                libc::sync_file_range(self.plain, o as i64, n as i64, BEFORE | WRITE | AFTER)
            };
            drop_cache(self.plain, o, n);
        }
        self.in_flight = (range.1 > 0).then_some(range);
        self.unflushed = self.off;
    }
}

impl DirectWriter {
    /// Starts a writer for `f` (an empty file we created and hold open for
    /// writing).
    pub(crate) fn open(f: &File) -> io::Result<DirectWriter> {
        let plain = reopen(f, libc::O_WRONLY)?;
        let (direct, align) = match dio_align(plain.as_raw_fd()) {
            None => (None, ALIGN),
            Some(align) => match reopen(f, libc::O_WRONLY | libc::O_DIRECT) {
                Ok(fd) => (Some(fd), align),
                Err(e) if no_direct(&e) => (None, ALIGN),
                Err(e) => return Err(e),
            },
        };
        let o_direct = direct.is_some();
        let mut sink = Sink {
            direct,
            plain: plain.as_raw_fd(),
            off: 0,
            unflushed: 0,
            in_flight: None,
        };
        let (tx, rx) = mpsc::sync_channel::<Job>(WRITE_BUFFERS - 1);
        let (back_tx, back) = mpsc::channel::<AlignedBuf>();
        let thread = std::thread::Builder::new()
            .name("myedit-write".into())
            .spawn(move || {
                for (buf, n) in rx {
                    sink.write(buf.slice(0, n))?;
                    let _ = back_tx.send(buf);
                }
                sink.flush();
                sink.flush();
                Ok(())
            })?;
        let mut cur = AlignedBuf::new();
        cur.reserve_aligned(WRITE_BLOCK, align);
        Ok(DirectWriter {
            tx: Some(tx),
            back,
            thread: Some(thread),
            plain,
            cur,
            fill: 0,
            allocated: 1,
            len: 0,
            align,
            o_direct,
        })
    }

    #[cfg(test)]
    pub(crate) fn is_o_direct(&self) -> bool {
        self.o_direct
    }

    fn failed(&mut self) -> io::Error {
        self.tx = None;
        match self.thread.take().map(|t| t.join()) {
            Some(Ok(Err(e))) => e,
            _ => io::Error::other("unbuffered writer stopped"),
        }
    }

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
        match self.tx.as_ref().map(|tx| tx.send((full, n))) {
            Some(Ok(())) => Ok(()),
            _ => Err(self.failed()),
        }
    }

    /// Writes the last block (padded to the alignment for `O_DIRECT`),
    /// waits for every write and trims the file to the bytes written.
    pub(crate) fn finish(mut self) -> io::Result<u64> {
        if self.fill > 0 {
            let fill = self.fill;
            let n = if self.o_direct {
                let n = fill.next_multiple_of(self.align);
                self.cur.slice_mut(fill, n - fill).fill(0);
                n
            } else {
                fill
            };
            self.submit(n)?;
        }
        self.tx = None;
        match self.thread.take().map(|t| t.join()) {
            Some(Ok(r)) => r?,
            _ => return Err(io::Error::other("unbuffered writer stopped")),
        }
        // SAFETY: plain syscall on a descriptor we own.
        if unsafe { libc::ftruncate(self.plain.as_raw_fd(), self.len as libc::off_t) } != 0 {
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

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for DirectWriter {
    fn drop(&mut self) {
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const GB: u64 = 1 << 30;

    #[test]
    fn meminfo_and_cgroup_caps() {
        let info = "MemTotal:       16303372 kB\nMemFree:         1000000 kB\nMemAvailable:   12000000 kB\n";
        let s = parse_meminfo(info).unwrap();
        assert_eq!(s.total, 16303372 * 1024);
        assert_eq!(s.avail, 12000000 * 1024);
        let old = "MemTotal: 2048 kB\nMemFree: 1024 kB\n";
        assert_eq!(parse_meminfo(old).unwrap().avail, 1024 * 1024);
        assert!(parse_meminfo("garbage").is_none());
        let s = MemStatus {
            total: 16 * GB,
            avail: 12 * GB,
        };
        // A 2 GB container with 1.5 GB in use.
        let c = cap(s, 2 * GB, 3 * GB / 2);
        assert_eq!((c.total, c.avail), (2 * GB, GB / 2));
        // Over the limit (cache counted in usage): nothing available.
        assert_eq!(cap(s, 2 * GB, 3 * GB).avail, 0);
        // The real system answers something sensible.
        let m = memory_status().unwrap();
        assert!(m.total > 0 && m.avail <= m.total, "{m:?}");
    }

    fn temp_file(name: &str, data: &[u8]) -> (std::path::PathBuf, File) {
        let p = std::env::temp_dir().join(format!("myedit-dio-{name}-{}", std::process::id()));
        std::fs::write(&p, data).unwrap();
        let f = File::open(&p).unwrap();
        (p, f)
    }

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 31 % 251) as u8).collect()
    }

    #[test]
    fn reads_match_and_fall_back_to_plain_reads() {
        let data = pattern((3 << 20) + 1234);
        let (p, f) = temp_file("read", &data);
        let d = Direct::open(&f, false).unwrap();
        eprintln!("O_DIRECT on {}: {}", p.display(), d.is_o_direct());
        let total = data.len() as u64;
        let mut buf = AlignedBuf::new();
        for (off, n) in [
            (0, 1),
            (5, 4091),
            (4095, 2),
            (0, data.len()),
            (data.len() - 7, 7),
        ] {
            let got = d.read(off as u64, n, total, &mut buf).unwrap();
            assert!(got == &data[off..off + n], "{off}+{n}");
        }
        assert!(
            d.read(total - 1, 2, total, &mut buf).is_err(),
            "past the end"
        );
        // Out of memory once: retried in halves.
        fault::take_sizes();
        fault::fail_next_reads(&[libc::ENOMEM]);
        let got = d.read(5, (3 << 20) - 10, total, &mut buf).unwrap();
        assert!(got == &data[5..(3 << 20) - 5]);
        let sizes = fault::take_sizes();
        assert!(
            sizes.len() >= 3 && sizes[1..].iter().all(|&n| n < sizes[0]),
            "{sizes:?}"
        );
        // A disk error fails that read only.
        fault::fail_next_reads(&[libc::EIO]);
        assert!(d.read(0, 100, total, &mut buf).is_err());
        assert!(d.read(0, 100, total, &mut buf).unwrap() == &data[..100]);
        // "Not supported": plain reads from then on, same bytes.
        fault::fail_next_reads(&[libc::EINVAL]);
        assert!(d.read(4096, 10, total, &mut buf).unwrap() == &data[4096..4106]);
        assert!(!d.is_o_direct());
        assert!(d.read(0, data.len(), total, &mut buf).unwrap() == &data[..]);
        drop((d, f));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn reader_follows_the_open_file_after_rename() {
        let data = pattern(1 << 20);
        let (p, f) = temp_file("rename", &data);
        let d = Direct::open(&f, false).unwrap();
        let other = p.with_extension("new");
        std::fs::write(&other, b"replacement").unwrap();
        std::fs::rename(&other, &p).unwrap();
        let mut buf = AlignedBuf::new();
        assert!(d.read(0, 4096, data.len() as u64, &mut buf).unwrap() == &data[..4096]);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn writer_round_trips_odd_sizes() {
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
            (80 << 20) + 4097,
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
            if i == 0 {
                eprintln!("O_DIRECT writes on {}: {}", dir.display(), w.is_o_direct());
            }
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
