//! Visible-line projection: which document lines are shown (folding,
//! filters, narrowing hide the others) and the mapping between document
//! lines and visible rows.
//!
//! The editor never lays out hidden lines: scrolling, caret movement, the
//! painter, the scrollbar, go-to-line and search jumps all go through
//! [`Projection`]. Other views (split window, hex view, syntax colouring)
//! use the same small API:
//!
//! * [`Projection::row_of_line`]: document line → visible row (the row of
//!   the first visible line at or after a hidden one);
//! * [`Projection::line_of_row`]: visible row → document line;
//! * [`Projection::is_visible`], [`Projection::next_visible`],
//!   [`Projection::prev_visible`];
//! * [`Projection::visible_lines`]: rows of a document of `n` lines.
//!
//! Storage is a [`LineSet`]: a rope of blocks of up to 4096 lines, each
//! either uniform (all shown / all hidden, no memory) or a 512-byte bitmap,
//! with prefix sums for O(log n) rank/select. A 37 M-line file filtered
//! line by line costs at most ~4.6 MB; folding a few regions costs a few
//! blocks. Edits that add or remove lines are spliced in place.

/// Lines per block (and its bitmap size in bits).
const CAP: usize = 4096;
const WORDS: usize = CAP / 64;

#[derive(Clone, Debug)]
struct Block {
    len: u32,
    ones: u32,
    /// `None`: uniform (all ones when `ones == len`, else all zeros).
    bits: Option<Box<[u64; WORDS]>>,
}

impl Block {
    fn uniform(len: u32, v: bool) -> Block {
        Block {
            len,
            ones: if v { len } else { 0 },
            bits: None,
        }
    }

    fn get(&self, i: u32) -> bool {
        match &self.bits {
            None => self.ones == self.len,
            Some(b) => (b[(i / 64) as usize] >> (i % 64)) & 1 == 1,
        }
    }

    /// Materialized bitmap.
    fn bitmap(&self) -> Box<[u64; WORDS]> {
        match &self.bits {
            Some(b) => b.clone(),
            None => {
                let mut b = Box::new([0u64; WORDS]);
                if self.ones == self.len {
                    set_bits(&mut b, 0, self.len, true);
                }
                b
            }
        }
    }

    /// Drops the bitmap of a uniform block.
    fn normalize(&mut self) {
        if self.ones == 0 || self.ones == self.len {
            self.bits = None;
        }
    }

    fn recount(&mut self) {
        if let Some(b) = &self.bits {
            self.ones = b.iter().map(|w| w.count_ones()).sum();
        }
        self.normalize();
    }

    /// Ones in `0..i`.
    fn rank(&self, i: u32) -> u32 {
        match &self.bits {
            None => {
                if self.ones == self.len {
                    i
                } else {
                    0
                }
            }
            Some(b) => {
                let w = (i / 64) as usize;
                let mut n: u32 = b[..w].iter().map(|x| x.count_ones()).sum();
                let r = i % 64;
                if r > 0 {
                    n += (b[w] & ((1u64 << r) - 1)).count_ones();
                }
                n
            }
        }
    }

    /// Position of the `k`-th one (0-based); `k < ones`.
    fn select(&self, mut k: u32) -> u32 {
        match &self.bits {
            None => k,
            Some(b) => {
                for (w, &x) in b.iter().enumerate() {
                    let c = x.count_ones();
                    if k < c {
                        let mut x = x;
                        for _ in 0..k {
                            x &= x - 1;
                        }
                        return w as u32 * 64 + x.trailing_zeros();
                    }
                    k -= c;
                }
                unreachable!("select past the ones of a block")
            }
        }
    }

    /// First position `>= i` with value `v`.
    fn next_with(&self, i: u32, v: bool) -> Option<u32> {
        if i >= self.len {
            return None;
        }
        match &self.bits {
            None => ((self.ones == self.len) == v).then_some(i),
            Some(b) => {
                let mut w = (i / 64) as usize;
                let mut x = if v { b[w] } else { !b[w] } & (!0u64 << (i % 64));
                loop {
                    if x != 0 {
                        let p = w as u32 * 64 + x.trailing_zeros();
                        return (p < self.len).then_some(p);
                    }
                    w += 1;
                    if w >= WORDS || w as u32 * 64 >= self.len {
                        return None;
                    }
                    x = if v { b[w] } else { !b[w] };
                }
            }
        }
    }

    /// Last position `<= i` with value `v`.
    fn prev_with(&self, i: u32, v: bool) -> Option<u32> {
        let i = i.min(self.len.checked_sub(1)?);
        match &self.bits {
            None => ((self.ones == self.len) == v).then_some(i),
            Some(b) => {
                let mut w = (i / 64) as usize;
                let sh = 63 - (i % 64);
                let mut x = (if v { b[w] } else { !b[w] }) << sh >> sh;
                loop {
                    if x != 0 {
                        return Some(w as u32 * 64 + 63 - x.leading_zeros());
                    }
                    if w == 0 {
                        return None;
                    }
                    w -= 1;
                    x = if v { b[w] } else { !b[w] };
                }
            }
        }
    }
}

/// Sets bits `from..to` of `b` to `v`.
fn set_bits(b: &mut [u64; WORDS], from: u32, to: u32, v: bool) {
    let mut i = from;
    while i < to {
        let w = (i / 64) as usize;
        let lo = i % 64;
        let hi = (to - w as u32 * 64).min(64);
        let mask = if hi - lo == 64 {
            !0
        } else {
            ((1u64 << (hi - lo)) - 1) << lo
        };
        if v {
            b[w] |= mask;
        } else {
            b[w] &= !mask;
        }
        i = w as u32 * 64 + hi;
    }
}

/// A set of line numbers `0..len` as a bit per line (see the module docs).
#[derive(Clone, Debug, Default)]
pub struct LineSet {
    blocks: Vec<Block>,
    /// `starts[i]`: first line of block `i`; `starts[blocks.len()] == len`.
    starts: Vec<u64>,
    /// `ranks[i]`: ones before block `i`.
    ranks: Vec<u64>,
}

impl LineSet {
    /// `len` lines, all set to `v`.
    pub fn new(len: u64, v: bool) -> LineSet {
        let mut s = LineSet::default();
        s.push_uniform(len, v);
        s.reindex(0);
        s
    }

    pub fn len(&self) -> u64 {
        self.starts.last().copied().unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Number of set lines.
    pub fn ones(&self) -> u64 {
        match self.blocks.last() {
            Some(b) => self.ranks[self.blocks.len() - 1] + u64::from(b.ones),
            None => 0,
        }
    }

    /// Approximate heap use, bytes.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn memory_bytes(&self) -> usize {
        self.blocks.len() * (std::mem::size_of::<Block>() + 16)
            + self.blocks.iter().filter(|b| b.bits.is_some()).count() * WORDS * 8
    }

    fn push_uniform(&mut self, mut n: u64, v: bool) {
        // Merge into a uniform tail block of the same value.
        if let Some(b) = self.blocks.last_mut() {
            let same = b.bits.is_none() && (b.ones == b.len) == v;
            if same && (b.len as usize) < CAP {
                let take = n.min((CAP - b.len as usize) as u64) as u32;
                b.len += take;
                if v {
                    b.ones += take;
                }
                n -= u64::from(take);
            }
        }
        while n > 0 {
            let take = n.min(CAP as u64) as u32;
            self.blocks.push(Block::uniform(take, v));
            n -= u64::from(take);
        }
    }

    /// Rebuilds the prefix sums from block `from` on.
    fn reindex(&mut self, from: usize) {
        let from = from
            .min(self.blocks.len())
            .min(self.starts.len().saturating_sub(1));
        self.starts.truncate(from);
        self.ranks.truncate(from);
        let (mut s, mut r) = if from == 0 {
            (0, 0)
        } else {
            let b = &self.blocks[from - 1];
            (
                self.starts[from - 1] + u64::from(b.len),
                self.ranks[from - 1] + u64::from(b.ones),
            )
        };
        for b in &self.blocks[from..] {
            self.starts.push(s);
            self.ranks.push(r);
            s += u64::from(b.len);
            r += u64::from(b.ones);
        }
        self.starts.push(s);
        self.ranks.push(r);
    }

    /// Block containing line `i < len`.
    fn block_of(&self, i: u64) -> usize {
        self.starts[..self.blocks.len()].partition_point(|&s| s <= i) - 1
    }

    pub fn get(&self, i: u64) -> bool {
        if i >= self.len() {
            return false;
        }
        let k = self.block_of(i);
        self.blocks[k].get((i - self.starts[k]) as u32)
    }

    /// Set lines in `0..i` (`i` may exceed `len`).
    pub fn rank(&self, i: u64) -> u64 {
        if i >= self.len() {
            return self.ones();
        }
        let k = self.block_of(i);
        self.ranks[k] + u64::from(self.blocks[k].rank((i - self.starts[k]) as u32))
    }

    /// The `k`-th set line (0-based).
    pub fn select(&self, k: u64) -> Option<u64> {
        if k >= self.ones() {
            return None;
        }
        let b = self.ranks[..self.blocks.len()].partition_point(|&r| r <= k) - 1;
        // Skip empty blocks sharing the same rank.
        let mut b = b;
        while u64::from(self.blocks[b].ones) <= k - self.ranks[b] {
            b += 1;
        }
        Some(self.starts[b] + u64::from(self.blocks[b].select((k - self.ranks[b]) as u32)))
    }

    /// First line `>= i` with value `v`.
    pub fn next_with(&self, i: u64, v: bool) -> Option<u64> {
        if i >= self.len() {
            return None;
        }
        let mut k = self.block_of(i);
        let mut off = (i - self.starts[k]) as u32;
        while k < self.blocks.len() {
            let b = &self.blocks[k];
            let skip = if v { b.ones == 0 } else { b.ones == b.len };
            if !skip {
                if let Some(p) = b.next_with(off, v) {
                    return Some(self.starts[k] + u64::from(p));
                }
            }
            k += 1;
            off = 0;
        }
        None
    }

    /// Last line `<= i` with value `v`.
    pub fn prev_with(&self, i: u64, v: bool) -> Option<u64> {
        if self.is_empty() {
            return None;
        }
        let i = i.min(self.len() - 1);
        let mut k = self.block_of(i);
        let mut off = (i - self.starts[k]) as u32;
        loop {
            let b = &self.blocks[k];
            let skip = if v { b.ones == 0 } else { b.ones == b.len };
            if !skip {
                if let Some(p) = b.prev_with(off, v) {
                    return Some(self.starts[k] + u64::from(p));
                }
            }
            if k == 0 {
                return None;
            }
            k -= 1;
            off = self.blocks[k].len.saturating_sub(1);
        }
    }

    /// Splits so that a block boundary falls at line `at` (`<= len`);
    /// returns the index of the block starting at `at`.
    fn split_at(&mut self, at: u64) -> usize {
        if at >= self.len() {
            return self.blocks.len();
        }
        let k = self.block_of(at);
        let off = (at - self.starts[k]) as u32;
        if off == 0 {
            return k;
        }
        let b = &self.blocks[k];
        let right = match &b.bits {
            None => Block::uniform(b.len - off, b.ones == b.len),
            Some(bits) => {
                let mut nb = Box::new([0u64; WORDS]);
                for i in off..b.len {
                    if (bits[(i / 64) as usize] >> (i % 64)) & 1 == 1 {
                        let j = i - off;
                        nb[(j / 64) as usize] |= 1 << (j % 64);
                    }
                }
                let mut r = Block {
                    len: b.len - off,
                    ones: 0,
                    bits: Some(nb),
                };
                r.recount();
                r
            }
        };
        let left = &mut self.blocks[k];
        if let Some(bits) = &mut left.bits {
            set_bits(bits, off, CAP as u32, false);
        }
        left.len = off;
        if left.bits.is_some() {
            left.recount();
        } else if left.ones != 0 {
            left.ones = off;
        }
        self.blocks.insert(k + 1, right);
        self.reindex(k);
        k + 1
    }

    /// Sets the lines of `r` (clamped to `len`) to `v`.
    pub fn set_range(&mut self, r: std::ops::Range<u64>, v: bool) {
        let (s, e) = (r.start.min(self.len()), r.end.min(self.len()));
        if s >= e {
            return;
        }
        let mut k = self.block_of(s);
        let first = k;
        let mut i = s;
        while i < e {
            let b = &mut self.blocks[k];
            let bs = self.starts[k];
            let lo = (i - bs) as u32;
            let hi = ((e - bs).min(u64::from(b.len))) as u32;
            let whole = lo == 0 && hi == b.len;
            if whole {
                *b = Block::uniform(b.len, v);
            } else if b.bits.is_some() || (b.ones == b.len) != v {
                let mut bits = b.bitmap();
                set_bits(&mut bits, lo, hi, v);
                b.bits = Some(bits);
                b.recount();
            }
            i = bs + u64::from(hi);
            k += 1;
        }
        self.reindex(first);
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn set(&mut self, i: u64, v: bool) {
        self.set_range(i..i + 1, v);
    }

    /// Replaces lines `at..at + removed` with `inserted` lines set to `v`
    /// (an edit that removed and added lines).
    pub fn splice(&mut self, at: u64, removed: u64, inserted: u64, v: bool) {
        let at = at.min(self.len());
        let end = (at + removed).min(self.len());
        let a = self.split_at(at);
        let b = self.split_at(end);
        self.blocks.drain(a..b);
        let mut mid = LineSet::default();
        mid.push_uniform(inserted, v);
        let n = mid.blocks.len();
        self.blocks.splice(a..a, mid.blocks);
        // Merge small neighbours so edits do not fragment the rope.
        let lo = a.saturating_sub(1);
        let hi = (a + n + 1).min(self.blocks.len());
        self.compact(lo, hi);
        self.reindex(lo);
    }

    /// Merges adjacent blocks in `lo..hi` while they fit in one block.
    fn compact(&mut self, lo: usize, hi: usize) {
        let mut i = lo;
        let mut hi = hi;
        while i + 1 < hi && i + 1 < self.blocks.len() {
            let (l, r) = (&self.blocks[i], &self.blocks[i + 1]);
            if l.len == 0 {
                self.blocks.remove(i);
                hi -= 1;
                continue;
            }
            if (l.len + r.len) as usize <= CAP {
                let merged = if l.bits.is_none()
                    && r.bits.is_none()
                    && (l.ones == l.len) == (r.ones == r.len)
                {
                    Block::uniform(l.len + r.len, l.ones == l.len)
                } else {
                    let mut bits = l.bitmap();
                    for j in 0..r.len {
                        if r.get(j) {
                            let p = l.len + j;
                            bits[(p / 64) as usize] |= 1 << (p % 64);
                        }
                    }
                    let mut m = Block {
                        len: l.len + r.len,
                        ones: 0,
                        bits: Some(bits),
                    };
                    m.recount();
                    m
                };
                self.blocks[i] = merged;
                self.blocks.remove(i + 1);
                hi -= 1;
            } else {
                i += 1;
            }
        }
        if let Some(b) = self.blocks.last() {
            if b.len == 0 {
                self.blocks.pop();
            }
        }
    }

    /// Appends `n` lines whose values are bits `0..n` of `bits`.
    pub fn append_bits(&mut self, bits: &[u64], n: u64) {
        let start = self.blocks.len().saturating_sub(1);
        let mut i = 0u64;
        while i < n {
            let w = bits[(i / 64) as usize];
            if i.is_multiple_of(64) && n - i >= 64 {
                // Uniform runs of whole words need no bitmap.
                if w == 0 || w == !0 {
                    let v = w != 0;
                    let mut j = i + 64;
                    while n - j >= 64 && bits[(j / 64) as usize] == w {
                        j += 64;
                    }
                    self.push_uniform(j - i, v);
                    i = j;
                    continue;
                }
                // A mixed word lands whole on an aligned tail.
                if self.blocks.last().is_none_or(|b| b.len as usize == CAP) {
                    self.blocks.push(Block::uniform(0, false));
                }
                let b = self.blocks.last_mut().expect("pushed");
                if b.len.is_multiple_of(64) {
                    if b.bits.is_none() {
                        b.bits = Some(b.bitmap());
                    }
                    if let Some(bm) = &mut b.bits {
                        bm[(b.len / 64) as usize] = w;
                    }
                    b.len += 64;
                    b.ones += w.count_ones();
                    i += 64;
                    continue;
                }
            }
            self.push_bit((w >> (i % 64)) & 1 == 1);
            i += 1;
        }
        for b in &mut self.blocks[start..] {
            b.normalize();
        }
        self.reindex(start);
    }

    /// Appends one line (in place; blocks are normalized by the caller).
    fn push_bit(&mut self, v: bool) {
        match self.blocks.last_mut() {
            Some(b) if (b.len as usize) < CAP => {
                if b.bits.is_none() && (b.ones == b.len) == v {
                    b.len += 1;
                    if v {
                        b.ones += 1;
                    }
                    return;
                }
                if b.bits.is_none() {
                    b.bits = Some(b.bitmap());
                }
                if let Some(bm) = &mut b.bits {
                    if v {
                        bm[(b.len / 64) as usize] |= 1 << (b.len % 64);
                    }
                }
                b.len += 1;
                if v {
                    b.ones += 1;
                }
            }
            _ => self.blocks.push(Block::uniform(1, v)),
        }
    }

    /// Appends `n` lines set to `v`.
    pub fn extend(&mut self, n: u64, v: bool) {
        let start = self.blocks.len().saturating_sub(1);
        self.push_uniform(n, v);
        self.reindex(start);
    }

    /// Keeps the lines `0..n`.
    pub fn truncate(&mut self, n: u64) {
        if n < self.len() {
            let k = self.split_at(n);
            self.blocks.truncate(k);
            self.reindex(k.saturating_sub(1));
        }
    }
}

/// Which document lines are visible (see the module docs).
#[derive(Clone, Debug)]
pub struct Projection {
    /// `None`: every line is visible.
    vis: Option<LineSet>,
    /// Lines at or past `vis.len()` are visible (folds) or hidden (a
    /// filter still running).
    tail_visible: bool,
    /// Bumped on every change (caches key on it).
    version: u64,
}

impl Default for Projection {
    fn default() -> Self {
        Projection {
            vis: None,
            tail_visible: true,
            version: 0,
        }
    }
}

impl Projection {
    pub fn identity() -> Projection {
        Projection::default()
    }

    /// Visible lines are the set lines of `vis`; lines past its end are
    /// visible when `tail_visible`.
    pub fn from_visible(vis: LineSet, tail_visible: bool) -> Projection {
        Projection {
            vis: Some(vis),
            tail_visible,
            version: 0,
        }
    }

    /// Replaces the content, keeping the version counter going.
    pub fn replace(&mut self, p: Projection) {
        let v = self.version + 1;
        *self = p;
        self.version = v;
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn is_identity(&self) -> bool {
        self.vis.is_none()
    }

    pub fn is_visible(&self, line: u64) -> bool {
        match &self.vis {
            None => true,
            Some(v) if line >= v.len() => self.tail_visible,
            Some(v) => v.get(line),
        }
    }

    /// First visible line `>= line` (unbounded: the caller limits it to
    /// the document).
    pub fn next_visible(&self, line: u64) -> Option<u64> {
        match &self.vis {
            None => Some(line),
            Some(v) => v
                .next_with(line, true)
                .or_else(|| self.tail_visible.then(|| line.max(v.len()))),
        }
    }

    /// Last visible line `<= line`.
    pub fn prev_visible(&self, line: u64) -> Option<u64> {
        match &self.vis {
            None => Some(line),
            Some(v) if line >= v.len() && self.tail_visible => Some(line),
            Some(v) => v.prev_with(line, true),
        }
    }

    /// Visible rows before document line `line`: the row of `line` when
    /// visible, else of the next visible line.
    pub fn row_of_line(&self, line: u64) -> u64 {
        match &self.vis {
            None => line,
            Some(v) => {
                let r = v.rank(line);
                if line > v.len() && self.tail_visible {
                    r + (line - v.len())
                } else {
                    r
                }
            }
        }
    }

    /// Document line shown on visible row `row`.
    pub fn line_of_row(&self, row: u64) -> Option<u64> {
        match &self.vis {
            None => Some(row),
            Some(v) => {
                let ones = v.ones();
                if row < ones {
                    v.select(row)
                } else if self.tail_visible {
                    Some(v.len() + (row - ones))
                } else {
                    None
                }
            }
        }
    }

    /// Visible rows of a document with `lines` lines (at least 1).
    pub fn visible_lines(&self, lines: u64) -> u64 {
        self.row_of_line(lines).max(1)
    }

    /// Hidden lines of a document with `lines` lines.
    pub fn hidden_lines(&self, lines: u64) -> u64 {
        lines.saturating_sub(self.row_of_line(lines))
    }

    /// Nearest visible line to `line`: itself, else the previous visible
    /// one, else the next.
    pub fn nearest_visible(&self, line: u64) -> u64 {
        self.prev_visible(line)
            .or_else(|| self.next_visible(line))
            .unwrap_or(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Small deterministic PRNG for the property tests (no extra crates).
    pub(crate) struct Rng(u64);
    impl Rng {
        pub(crate) fn new(seed: u64) -> Rng {
            Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
        }
        pub(crate) fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        pub(crate) fn below(&mut self, n: u64) -> u64 {
            if n == 0 {
                0
            } else {
                self.next() % n
            }
        }
    }

    fn check(set: &LineSet, model: &[bool]) {
        assert_eq!(set.len(), model.len() as u64);
        let ones: Vec<u64> = (0..model.len() as u64)
            .filter(|&i| model[i as usize])
            .collect();
        assert_eq!(set.ones(), ones.len() as u64);
        for (k, &l) in ones.iter().enumerate() {
            assert_eq!(set.select(k as u64), Some(l), "select {k}");
            assert_eq!(set.rank(l), k as u64, "rank {l}");
        }
        assert_eq!(set.select(ones.len() as u64), None);
        for i in 0..model.len() as u64 {
            assert_eq!(set.get(i), model[i as usize], "get {i}");
        }
    }

    #[test]
    fn random_operations_match_a_vec_model() {
        for seed in 1..40 {
            let mut rng = Rng::new(seed);
            let n = rng.below(20_000);
            let v0 = rng.below(2) == 1;
            let mut model = vec![v0; n as usize];
            let mut set = LineSet::new(n, v0);
            for _ in 0..25 {
                let len = model.len() as u64;
                match rng.below(5) {
                    0 | 1 => {
                        let s = rng.below(len + 1);
                        let e = (s + rng.below(9000)).min(len);
                        let v = rng.below(2) == 1;
                        set.set_range(s..e, v);
                        model[s as usize..e as usize].fill(v);
                    }
                    2 => {
                        let at = rng.below(len + 1);
                        let rem = rng.below(300).min(len - at);
                        let ins = rng.below(6000);
                        let v = rng.below(2) == 1;
                        set.splice(at, rem, ins, v);
                        model.splice(
                            at as usize..(at + rem) as usize,
                            std::iter::repeat_n(v, ins as usize),
                        );
                    }
                    3 => {
                        let k = rng.below(3000);
                        let words: Vec<u64> = (0..k.div_ceil(64))
                            .map(|_| match rng.below(3) {
                                0 => 0,
                                1 => !0,
                                _ => rng.next(),
                            })
                            .collect();
                        set.append_bits(&words, k);
                        for i in 0..k {
                            model.push((words[(i / 64) as usize] >> (i % 64)) & 1 == 1);
                        }
                    }
                    _ => {
                        let t = rng.below(len + 1);
                        set.truncate(t);
                        model.truncate(t as usize);
                    }
                }
            }
            check(&set, &model);
            // next/prev against the model.
            for _ in 0..200 {
                let i = rng.below(model.len() as u64 + 2);
                let v = rng.below(2) == 1;
                let want_next = (i..model.len() as u64).find(|&j| model[j as usize] == v);
                assert_eq!(set.next_with(i, v), want_next, "next {i} {v}");
                let want_prev = (0..=i.min((model.len() as u64).saturating_sub(1)))
                    .rev()
                    .find(|&j| !model.is_empty() && model[j as usize] == v);
                assert_eq!(set.prev_with(i, v), want_prev, "prev {i} {v}");
            }
        }
    }

    #[test]
    fn projection_round_trips() {
        for seed in 1..60 {
            let mut rng = Rng::new(seed * 7 + 3);
            let n = 1 + rng.below(50_000);
            let mut set = LineSet::new(n, true);
            for _ in 0..rng.below(40) {
                let s = rng.below(n);
                let e = (s + rng.below(5000)).min(n);
                set.set_range(s..e, rng.below(3) == 0);
            }
            let tail = rng.below(2) == 0;
            let p = Projection::from_visible(set.clone(), tail);
            let total = n + if tail { rng.below(100) } else { 0 };
            let rows = p.visible_lines(total);
            // row -> line -> row is the identity for every visible row.
            for _ in 0..500 {
                let r = rng.below(rows);
                if let Some(l) = p.line_of_row(r) {
                    assert!(p.is_visible(l));
                    assert_eq!(p.row_of_line(l), r, "seed {seed} row {r}");
                }
            }
            // line -> row -> line lands on the line or the next visible one.
            for _ in 0..500 {
                let l = rng.below(total);
                let r = p.row_of_line(l);
                match p.line_of_row(r) {
                    Some(back) => {
                        assert!(back >= l);
                        assert_eq!(
                            Some(back),
                            p.next_visible(l).filter(|&x| x < total.max(back + 1))
                        );
                        if p.is_visible(l) {
                            assert_eq!(back, l);
                        }
                    }
                    None => assert!(p.next_visible(l).is_none_or(|x| x >= total)),
                }
                if let Some(pv) = p.prev_visible(l) {
                    assert!(pv <= l && p.is_visible(pv));
                }
            }
        }
    }

    #[test]
    fn identity_and_tail() {
        let p = Projection::identity();
        assert_eq!(p.row_of_line(17), 17);
        assert_eq!(p.line_of_row(17), Some(17));
        assert_eq!(p.visible_lines(0), 1);
        let mut s = LineSet::new(10, false);
        s.set(3, true);
        s.set(7, true);
        let p = Projection::from_visible(s.clone(), false);
        assert_eq!(p.visible_lines(10), 2);
        assert_eq!(p.line_of_row(1), Some(7));
        assert_eq!(p.line_of_row(2), None);
        assert_eq!(p.row_of_line(5), 1);
        assert_eq!(p.next_visible(8), None);
        assert_eq!(p.prev_visible(5), Some(3));
        assert_eq!(p.nearest_visible(0), 3);
        let p = Projection::from_visible(s, true);
        assert_eq!(p.visible_lines(12), 4);
        assert_eq!(p.line_of_row(2), Some(10));
        assert_eq!(p.next_visible(8), Some(10));
    }

    /// 37 M lines filtered every other line: bounded memory, fast queries.
    #[test]
    fn huge_alternating_filter_is_compact() {
        let n = 37_000_000u64;
        let words = vec![0x5555_5555_5555_5555u64; n.div_ceil(64) as usize];
        let t = std::time::Instant::now();
        let mut s = LineSet::default();
        for c in words.chunks(1 << 14) {
            s.append_bits(c, (c.len() * 64) as u64);
        }
        s.truncate(n);
        let built = t.elapsed();
        assert_eq!(s.ones(), n / 2);
        let mem = s.memory_bytes();
        assert!(mem < 8 << 20, "{mem} bytes");
        let p = Projection::from_visible(s, false);
        let t = std::time::Instant::now();
        for i in 0..100_000u64 {
            let l = (i * 367) % n;
            let r = p.row_of_line(l);
            let back = p.line_of_row(r).unwrap();
            assert_eq!(back, l + (l % 2));
        }
        let q = t.elapsed();
        eprintln!("37M alternating: build {built:?}, {mem} bytes, 100k round trips {q:?}");
        assert!(q.as_secs_f64() < 5.0);
    }
}
