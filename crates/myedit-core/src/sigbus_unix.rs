//! SIGBUS safety for memory-mapped files (Unix).
//!
//! Windows refuses to let anyone shrink a file we have mapped; Unix does
//! not. When another process truncates a mapped file (logrotate's
//! `copytruncate`, a program rewriting it in place, a network file going
//! away), touching a page past the new end raises SIGBUS, whose default
//! action kills the editor.
//!
//! Every file mapping registers its address range in a fixed, lock-free
//! table ([`guard`]). A process-wide SIGBUS handler looks the faulting
//! address up: inside one of our mappings it maps anonymous zero pages
//! over the rest of that mapping (`mmap(MAP_FIXED)`, a plain system call,
//! safe in a signal handler) and returns, so the faulting read is restarted
//! and sees zeros instead of crashing; the mapping's counter records the
//! event ([`MapGuard::faults`]). Faults anywhere else go to the previous
//! handler (Rust's stack-overflow handler) or the default action, exactly
//! as before. No `sigsetjmp`/`longjmp`: the interrupted code simply
//! continues with zeros, which is sound for our read-only byte slices.
//!
//! The document notices the change through its usual on-disk check (size
//! and modification time) and the user can reload; until then the vanished
//! part of the file reads as NUL bytes, and saving is refused unless the
//! user confirms (`Document::source_damaged`).
//!
//! A SIGBUS sent by another process (`kill -BUS`, `si_code <= 0`) is no
//! fault of ours: it is ignored, so it can neither kill the editor nor
//! switch the protection off.
//!
//! A slot's range is published under a generation counter (a seqlock): odd
//! while it changes, so the handler never pairs the start of one mapping
//! with the end of another.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Once, OnceLock};

const SLOTS: usize = 1024;

struct Slot {
    busy: AtomicBool,
    /// Odd while `start`/`end` are being changed.
    gen: AtomicU64,
    start: AtomicUsize,
    end: AtomicUsize,
    faults: AtomicU32,
}

#[allow(clippy::declare_interior_mutable_const)]
const EMPTY: Slot = Slot {
    busy: AtomicBool::new(false),
    gen: AtomicU64::new(0),
    start: AtomicUsize::new(0),
    end: AtomicUsize::new(0),
    faults: AtomicU32::new(0),
};

static TABLE: [Slot; SLOTS] = [EMPTY; SLOTS];
static PAGE: AtomicUsize = AtomicUsize::new(4096);
static PREVIOUS: OnceLock<libc::sigaction> = OnceLock::new();
static INSTALL: Once = Once::new();

/// Registration of one mapping; dropping it unregisters the range (drop it
/// before unmapping).
pub(crate) struct MapGuard {
    slot: usize,
}

impl MapGuard {
    /// SIGBUS faults absorbed in this mapping (the file shrank under it).
    pub(crate) fn faults(&self) -> u32 {
        TABLE[self.slot].faults.load(Ordering::Relaxed)
    }
}

impl Slot {
    /// Publishes a new range (0..0: none). Only the slot's owner calls it.
    fn set(&self, start: usize, end: usize) {
        self.gen.fetch_add(1, Ordering::AcqRel); // odd: changing
        self.start.store(start, Ordering::Release);
        self.end.store(end, Ordering::Release);
        self.gen.fetch_add(1, Ordering::AcqRel); // even: stable
    }

    /// A consistent `(start, end)`, or `None` while it is being changed.
    fn range(&self) -> Option<(usize, usize)> {
        for _ in 0..64 {
            let g = self.gen.load(Ordering::Acquire);
            if g % 2 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let start = self.start.load(Ordering::Acquire);
            let end = self.end.load(Ordering::Acquire);
            if self.gen.load(Ordering::Acquire) == g {
                return Some((start, end));
            }
        }
        None
    }
}

impl Drop for MapGuard {
    fn drop(&mut self) {
        let s = &TABLE[self.slot];
        s.set(0, 0);
        s.busy.store(false, Ordering::Release);
    }
}

/// Protects the mapping `ptr..ptr + len` against SIGBUS. `None` when the
/// table is full (the mapping then behaves as without this module).
pub(crate) fn guard(ptr: *const u8, len: usize) -> Option<MapGuard> {
    if len == 0 {
        return None;
    }
    install();
    let (start, end) = (ptr as usize, ptr as usize + len);
    for (i, s) in TABLE.iter().enumerate() {
        if s.busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            s.faults.store(0, Ordering::Relaxed);
            s.set(start, end);
            return Some(MapGuard { slot: i });
        }
    }
    None
}

fn install() {
    INSTALL.call_once(|| {
        // SAFETY: plain libc calls with properly initialized structs; the
        // previous action is saved before ours can run.
        unsafe {
            let page = libc::sysconf(libc::_SC_PAGESIZE);
            if page > 0 {
                PAGE.store(page as usize, Ordering::Relaxed);
            }
            let mut old: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGBUS, std::ptr::null(), &mut old);
            let _ = PREVIOUS.set(old);
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_sigbus as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_RESTART;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(libc::SIGBUS, &sa, std::ptr::null_mut());
        }
    });
}

/// `si_code` of a SIGBUS sent by a process (`kill`, `sigqueue`, `tgkill`)
/// rather than raised by a memory access.
pub(crate) fn sent_by_a_process(si_code: libc::c_int) -> bool {
    si_code <= 0
}

extern "C" fn on_sigbus(sig: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    // SAFETY: the kernel passes a valid siginfo for SA_SIGINFO handlers.
    let code = unsafe { (*info).si_code };
    if sent_by_a_process(code) {
        // `kill -BUS`: nothing faulted. Ignore it rather than chaining to
        // the default action (which would kill us, or leave SIGBUS
        // unprotected from then on).
        return;
    }
    // SAFETY: as above.
    let addr = unsafe { (*info).si_addr() } as usize;
    let page = PAGE.load(Ordering::Relaxed);
    for s in TABLE.iter() {
        let Some((start, end)) = s.range() else {
            continue;
        };
        if start == 0 || addr < start || addr >= end {
            continue;
        }
        let from = addr & !(page - 1);
        let to = end.next_multiple_of(page);
        // SAFETY: replaces pages of our own read-only file mapping (still
        // registered, so not unmapped yet) with anonymous zero pages.
        let r = unsafe {
            libc::mmap(
                from as *mut libc::c_void,
                to - from,
                libc::PROT_READ,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
                -1,
                0,
            )
        };
        if r != libc::MAP_FAILED {
            s.faults.fetch_add(1, Ordering::Relaxed);
            return;
        }
        break;
    }
    // Not ours: whatever handled SIGBUS before us.
    match PREVIOUS.get() {
        Some(old) if old.sa_sigaction > libc::SIG_IGN => {
            // SAFETY: calling the previously installed handler with the
            // signature its flags declare.
            unsafe {
                if old.sa_flags & libc::SA_SIGINFO != 0 {
                    let f: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
                        std::mem::transmute(old.sa_sigaction);
                    f(sig, info, ctx);
                } else {
                    let f: extern "C" fn(libc::c_int) = std::mem::transmute(old.sa_sigaction);
                    f(sig);
                }
            }
        }
        _ => {
            // Default action: restore it and return, so the faulting
            // instruction runs again and the process dies as it would have.
            // SAFETY: async-signal-safe libc call.
            unsafe {
                libc::signal(libc::SIGBUS, libc::SIG_DFL);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};

    #[test]
    fn truncated_mapping_reads_zeros_instead_of_crashing() {
        let p = std::env::temp_dir().join(format!("myedit-sigbus-{}", std::process::id()));
        let page = PAGE.load(Ordering::Relaxed).max(4096);
        let data: Vec<u8> = (0..page * 8).map(|i| (i % 250 + 1) as u8).collect();
        fs::write(&p, &data).unwrap();
        let f = fs::File::open(&p).unwrap();
        // SAFETY: test mapping of our own temp file.
        let m = unsafe { memmap2::Mmap::map(&f).unwrap() };
        let g = guard(m.as_ptr(), m.len()).unwrap();
        assert_eq!(m[page * 5], data[page * 5]);
        // Another writer shrinks the file to one page and a half.
        OpenOptions::new()
            .write(true)
            .open(&p)
            .unwrap()
            .set_len((page + page / 2) as u64)
            .unwrap();
        // SAFETY: reads of the (still mapped) range; the vanished pages
        // must read as zeros instead of raising SIGBUS.
        let read = |i: usize| unsafe { std::ptr::read_volatile(m.as_ptr().add(i)) };
        assert_eq!(read(10), data[10], "pages that still exist are intact");
        assert_eq!(read(page * 6 + 3), 0);
        assert_eq!(read(page * 2), 0);
        assert!(g.faults() >= 1);
        // Every byte of the mapping is readable now.
        let sum: u64 = (0..m.len()).step_by(997).map(|i| read(i) as u64).sum();
        assert!(sum > 0);
        drop(g);
        drop(m);
        let _ = fs::remove_file(p);
    }

    #[test]
    fn signals_sent_by_processes_are_told_apart() {
        // SI_USER (kill), SI_QUEUE, SI_TKILL vs. BUS_ADRERR / BUS_OBJERR.
        for c in [0, -1, -6] {
            assert!(sent_by_a_process(c), "{c}");
        }
        for c in [libc::BUS_ADRALN, libc::BUS_ADRERR, libc::BUS_OBJERR] {
            assert!(!sent_by_a_process(c), "{c}");
        }
    }

    #[test]
    fn slot_ranges_are_consistent_while_republished() {
        let s = &TABLE[SLOTS - 1];
        let stop = AtomicBool::new(false);
        std::thread::scope(|sc| {
            sc.spawn(|| {
                let mut k = 1usize;
                while !stop.load(Ordering::Relaxed) {
                    // Every published range has end == 2 * start.
                    s.set(k * 4096, k * 8192);
                    k = k % 1000 + 1;
                }
            });
            for _ in 0..200_000 {
                if let Some((a, b)) = s.range() {
                    assert!(a == 0 && b == 0 || b == 2 * a, "{a:#x}..{b:#x}");
                }
            }
            stop.store(true, Ordering::Relaxed);
        });
        s.set(0, 0);
    }

    #[test]
    fn slots_are_reused() {
        let buf = [0u8; 64];
        let guards: Vec<_> = (0..10).map(|_| guard(buf.as_ptr(), 64).unwrap()).collect();
        let slots: Vec<usize> = guards.iter().map(|g| g.slot).collect();
        drop(guards);
        let again = guard(buf.as_ptr(), 64).unwrap();
        assert!(slots.contains(&again.slot));
        assert!(guard(buf.as_ptr(), 0).is_none());
    }
}
