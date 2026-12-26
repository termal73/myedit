//! UTF-16 <-> UTF-8 conversions at the plug-in boundary.
//!
//! The plug-in ABI is UTF-16 everywhere (columns are UTF-16 code units from
//! the start of the line); My Edit's core is UTF-8 with byte offsets and may
//! hold invalid UTF-8 bytes (shown as U+FFFD, round-tripped on save). Here
//! every invalid byte counts as one UTF-16 unit (U+FFFD), so column mapping
//! is consistent in both directions.

/// UTF-16 code units of `bytes` (invalid UTF-8 bytes count one each).
pub fn utf16_len(bytes: &[u8]) -> u64 {
    let mut n = 0u64;
    for chunk in bytes.utf8_chunks() {
        n += chunk
            .valid()
            .chars()
            .map(|c| c.len_utf16() as u64)
            .sum::<u64>();
        n += chunk.invalid().len() as u64;
    }
    n
}

/// Byte offset inside `bytes` of UTF-16 column `col`. Columns past the end
/// clamp to `bytes.len()`; a column that falls on the low half of a
/// surrogate pair snaps to the start of that character.
pub fn byte_of_utf16_col(bytes: &[u8], col: u64) -> usize {
    let mut units = 0u64;
    let mut off = 0usize;
    for chunk in bytes.utf8_chunks() {
        for c in chunk.valid().chars() {
            let w = c.len_utf16() as u64;
            if units + w > col {
                return off;
            }
            units += w;
            off += c.len_utf8();
        }
        for _ in chunk.invalid() {
            if units >= col {
                return off;
            }
            units += 1;
            off += 1;
        }
    }
    off
}

/// UTF-16 of possibly invalid UTF-8 (each invalid byte becomes U+FFFD).
pub fn to_utf16(bytes: &[u8]) -> Vec<u16> {
    let mut out = Vec::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        out.extend(chunk.valid().encode_utf16());
        out.extend(std::iter::repeat_n(0xFFFD, chunk.invalid().len()));
    }
    out
}

/// UTF-16 to UTF-8; unpaired surrogates become U+FFFD.
pub fn from_utf16(units: &[u16]) -> String {
    String::from_utf16_lossy(units)
}

/// UTF-16 for a Rust string, NUL-terminated.
pub fn wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Length of the NUL-terminated wide string at `p`, at most `max` units.
///
/// # Safety
/// `p` must be readable up to its terminator or `max` units.
pub unsafe fn wcslen(p: *const u16, max: usize) -> usize {
    let mut n = 0;
    // SAFETY: caller guarantees readability up to the NUL or `max`.
    while n < max && unsafe { *p.add(n) } != 0 {
        n += 1;
    }
    n
}

/// Upper bound for strings read from plug-in pointers (64 Mi units).
pub const MAX_IN_STRING: usize = 64 << 20;

/// The NUL-terminated wide string at `p` (`None` for a null pointer, or
/// on Windows when reading it faults: length and copy go through the SEH
/// barrier, in bounded chunks).
///
/// # Safety
/// `p` must be null or a valid NUL-terminated UTF-16 string.
pub unsafe fn read_wstr(p: *const u16) -> Option<String> {
    // SAFETY: forwarded caller guarantee.
    unsafe { read_wunits(p) }.map(|u| from_utf16(&u))
}

/// The units of the NUL-terminated wide string at `p` (copied; at most
/// [`MAX_IN_STRING`]).
///
/// # Safety
/// As [`read_wstr`].
pub unsafe fn read_wunits(p: *const u16) -> Option<Vec<u16>> {
    if p.is_null() {
        return None;
    }
    #[cfg(windows)]
    {
        // SAFETY: barrier-protected length and copy.
        unsafe { crate::win::seh::read_wide(p, MAX_IN_STRING) }.ok()
    }
    #[cfg(not(windows))]
    {
        // SAFETY: forwarded caller guarantee.
        let n = unsafe { wcslen(p, MAX_IN_STRING) };
        // SAFETY: `n` units were just read.
        Some(unsafe { std::slice::from_raw_parts(p, n) }.to_vec())
    }
}

/// The SDK's "(cch, buffer)" output convention: returns the size required
/// for `s` *including* the terminating NUL; when `buf` is non-null and
/// `cch > 0` copies as much as fits (truncating) and NUL-terminates.
///
/// # Safety
/// `buf` must be null or writable for `cch` units.
pub unsafe fn write_wbuf(buf: *mut u16, cch: usize, s: &[u16]) -> usize {
    if !buf.is_null() && cch > 0 {
        let n = s.len().min(cch - 1);
        // SAFETY: `n + 1 <= cch` units are writable per the caller.
        unsafe {
            std::ptr::copy_nonoverlapping(s.as_ptr(), buf, n);
            *buf.add(n) = 0;
        }
    }
    s.len() + 1
}

/// [`write_wbuf`] for a fixed `MAX_PATH` buffer (the `EI_*` string calls).
///
/// # Safety
/// `buf` must be null or writable for 260 units.
pub unsafe fn write_max_path(buf: *mut u16, s: &str) -> usize {
    let w: Vec<u16> = s.encode_utf16().collect();
    // SAFETY: forwarded caller guarantee.
    unsafe { write_wbuf(buf, 260, &w) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_count_surrogates_and_invalid_bytes() {
        assert_eq!(utf16_len(b"abc"), 3);
        assert_eq!(utf16_len("ñandú".as_bytes()), 5);
        assert_eq!(utf16_len("a😀b".as_bytes()), 4);
        assert_eq!(utf16_len(b"a\xffb"), 3);
        assert_eq!(utf16_len(b"\xe2\x82"), 2); // each invalid byte is one unit
    }

    #[test]
    fn columns_map_back_to_bytes() {
        let s = "a😀bñ".as_bytes();
        assert_eq!(byte_of_utf16_col(s, 0), 0);
        assert_eq!(byte_of_utf16_col(s, 1), 1);
        assert_eq!(byte_of_utf16_col(s, 2), 1); // inside the pair: snaps back
        assert_eq!(byte_of_utf16_col(s, 3), 5);
        assert_eq!(byte_of_utf16_col(s, 4), 6);
        assert_eq!(byte_of_utf16_col(s, 5), 8);
        assert_eq!(byte_of_utf16_col(s, 99), 8);
        let bad = b"x\xff\xfey";
        assert_eq!(byte_of_utf16_col(bad, 2), 2);
        assert_eq!(byte_of_utf16_col(bad, 3), 3);
        assert_eq!(byte_of_utf16_col(bad, 4), 4);
        for col in 0..=5 {
            let b = byte_of_utf16_col(s, col);
            assert!(utf16_len(&s[..b]) <= col);
        }
    }

    #[test]
    fn conversions_round_trip() {
        let s = "héllo 😀 wörld";
        let w = to_utf16(s.as_bytes());
        assert_eq!(from_utf16(&w), s);
        assert_eq!(to_utf16(b"a\xffb"), vec![97, 0xFFFD, 98]);
        assert_eq!(from_utf16(&[0xD800, 97]), "\u{FFFD}a");
    }

    #[test]
    fn buffer_convention_reports_size_with_nul() {
        let s: Vec<u16> = "hola".encode_utf16().collect();
        // SAFETY: null buffer is a size query.
        assert_eq!(unsafe { write_wbuf(std::ptr::null_mut(), 0, &s) }, 5);
        let mut buf = [0xAAAAu16; 3];
        // SAFETY: 3 writable units.
        assert_eq!(unsafe { write_wbuf(buf.as_mut_ptr(), 3, &s) }, 5);
        assert_eq!(buf, [104, 111, 0]);
        let mut big = [1u16; 8];
        // SAFETY: 8 writable units.
        unsafe { write_wbuf(big.as_mut_ptr(), 8, &s) };
        assert_eq!(&big[..5], &[104, 111, 108, 97, 0]);
        let w = wide_nul("x");
        // SAFETY: NUL-terminated.
        assert_eq!(unsafe { read_wstr(w.as_ptr()) }.as_deref(), Some("x"));
        // SAFETY: null pointer.
        assert_eq!(unsafe { read_wstr(std::ptr::null()) }, None);
    }
}
