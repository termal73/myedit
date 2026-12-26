//! Persistent piece tree: a B-tree of compact, immutable pieces.
//!
//! * A [`Piece`] is 16 bytes: buffer id (24 bits) + start offset (40 bits),
//!   a 32-bit length and its standalone line-break count with three flags.
//! * Leaves hold up to [`LEAF_CAP`] pieces in one array, inner nodes up to
//!   [`INNER_CAP`] children together with each child's [`Summary`] (byte
//!   length, line breaks, CR/LF junction flags), so offset ↔ line queries,
//!   inserts and deletes are O(log n) and touch few, cache-friendly nodes.
//! * Nodes are shared through `Arc` and edited by path copying
//!   (`Arc::make_mut`): edits are in place when a node is not shared and
//!   copy-on-write when an undo step or a snapshot (a background save or
//!   search) still references it. Cloning a [`Tree`] is O(1), so an undo step
//!   is just an old root. The bytes copied because of sharing are reported to
//!   the caller: that is the memory an old root keeps alive on its own.
//! * Large piece sets (replace all) are built bottom-up with [`Builder`]
//!   instead of by repeated insertion.

use std::fmt;
use std::sync::Arc;

use crate::index::{count_terminators, nth_terminator_end, Original};
use crate::source::Source;
use crate::view::touched;

/// Maximum length of a piece pointing into an add buffer. Keeps per-piece
/// scans (break counting, k-th break lookup) cheap.
pub(crate) const MAX_ADD_PIECE: u64 = 64 * 1024;

/// Maximum length of any piece (original files are split into pieces of at
/// most this size), so that the length and the break count fit their fields.
pub(crate) const MAX_PIECE: u64 = 1 << 28;

/// Buffer ids and offsets inside a buffer must fit in 24 / 40 bits.
pub(crate) const MAX_BUFS: u64 = 1 << 24;
pub(crate) const MAX_OFFSET: u64 = 1 << 40;

/// Pieces of original buffers up to this length have their breaks counted
/// directly on the bytes (exact even where the line index has not arrived
/// yet, and cheaper than two index lookups).
const DIRECT_COUNT: u64 = 64 * 1024;

/// Maximum pieces per leaf / children per inner node.
pub(crate) const LEAF_CAP: usize = 64;
pub(crate) const INNER_CAP: usize = 32;

const BREAKS_MASK: u32 = (1 << 29) - 1;
const FIRST_LF: u32 = 1 << 29;
const LAST_CR: u32 = 1 << 30;
const COMPLETE: u32 = 1 << 31;

/// A contiguous range of one buffer, with its standalone line-break count
/// (a trailing `\r` counts as a break; the junction with the next piece is
/// fixed up by [`Summary::combine`]). `complete` is false while the piece
/// lies (partly) beyond the indexed region of its original buffer; the break
/// count then covers only the indexed part.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Piece {
    /// Buffer id (high 24 bits) and start offset (low 40 bits).
    pos: u64,
    len: u32,
    /// Breaks (29 bits) and the `FIRST_LF`, `LAST_CR`, `COMPLETE` flags.
    meta: u32,
}

impl Piece {
    pub(crate) fn new(
        buf: u32,
        start: u64,
        len: u64,
        breaks: u64,
        first_lf: bool,
        last_cr: bool,
        complete: bool,
    ) -> Piece {
        debug_assert!(u64::from(buf) < MAX_BUFS, "buffer id {buf}");
        debug_assert!(len > 0 && len <= MAX_PIECE && start + len <= MAX_OFFSET && breaks <= len);
        let mut meta = breaks as u32;
        if first_lf {
            meta |= FIRST_LF;
        }
        if last_cr {
            meta |= LAST_CR;
        }
        if complete {
            meta |= COMPLETE;
        }
        Piece {
            pos: (u64::from(buf) << 40) | start,
            len: len as u32,
            meta,
        }
    }

    /// Piece over `bytes`, which are `buf[start..start + bytes.len()]`.
    pub(crate) fn of_bytes(buf: u32, start: u64, s: &[u8]) -> Piece {
        Piece::new(
            buf,
            start,
            s.len() as u64,
            count_terminators(s, 0, s.len()),
            s[0] == b'\n',
            s[s.len() - 1] == b'\r',
            true,
        )
    }

    #[inline]
    pub(crate) fn buf(&self) -> u32 {
        (self.pos >> 40) as u32
    }

    #[inline]
    pub(crate) fn start(&self) -> u64 {
        self.pos & (MAX_OFFSET - 1)
    }

    #[inline]
    pub(crate) fn len(&self) -> u64 {
        u64::from(self.len)
    }

    #[inline]
    pub(crate) fn breaks(&self) -> u64 {
        u64::from(self.meta & BREAKS_MASK)
    }

    #[inline]
    pub(crate) fn first_lf(&self) -> bool {
        self.meta & FIRST_LF != 0
    }

    #[inline]
    pub(crate) fn last_cr(&self) -> bool {
        self.meta & LAST_CR != 0
    }

    #[inline]
    pub(crate) fn complete(&self) -> bool {
        self.meta & COMPLETE != 0
    }

    /// `self` followed by `next` as one piece, if they are contiguous in the
    /// same buffer, both complete and the result is at most `limit` long.
    pub(crate) fn join(&self, next: &Piece, limit: u64) -> Option<Piece> {
        if self.buf() != next.buf()
            || self.start() + self.len() != next.start()
            || self.len() + next.len() > limit
            || !self.complete()
            || !next.complete()
        {
            return None;
        }
        let breaks = self.breaks() + next.breaks() - u64::from(self.last_cr() && next.first_lf());
        Some(Piece::new(
            self.buf(),
            self.start(),
            self.len() + next.len(),
            breaks,
            self.first_lf(),
            next.last_cr(),
            true,
        ))
    }
}

impl fmt::Debug for Piece {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Piece(buf {} @{}+{}, {} breaks",
            self.buf(),
            self.start(),
            self.len(),
            self.breaks()
        )?;
        if !self.complete() {
            f.write_str(", incomplete")?;
        }
        f.write_str(")")
    }
}

/// Monoid summary of a sequence of pieces.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Summary {
    pub bytes: u64,
    pub breaks: u64,
    /// Number of incomplete pieces.
    pub incomplete: u32,
    /// Number of pieces.
    pub pieces: u32,
    pub first_lf: bool,
    pub last_cr: bool,
}

impl Summary {
    #[inline]
    pub(crate) fn of(p: &Piece) -> Summary {
        Summary {
            bytes: p.len(),
            breaks: p.breaks(),
            incomplete: u32::from(!p.complete()),
            pieces: 1,
            first_lf: p.first_lf(),
            last_cr: p.last_cr(),
        }
    }

    /// Concatenation: a `\r` ending `self` followed by a `\n` starting `o`
    /// form a single CRLF break, counted once.
    #[inline]
    pub(crate) fn combine(self, o: Summary) -> Summary {
        if self.bytes == 0 {
            return o;
        }
        if o.bytes == 0 {
            return self;
        }
        Summary {
            bytes: self.bytes + o.bytes,
            breaks: (self.breaks + o.breaks).saturating_sub(u64::from(self.last_cr && o.first_lf)),
            incomplete: self.incomplete + o.incomplete,
            pieces: self.pieces + o.pieces,
            first_lf: self.first_lf,
            last_cr: o.last_cr,
        }
    }
}

/// A buffer pieces can point into.
#[derive(Clone)]
pub(crate) enum Buf {
    Original(Arc<Original>),
    Add(Arc<Vec<u8>>),
}

/// Read access to every buffer: the frozen table plus the growing "current"
/// add block, whose id is `table.len()`.
#[derive(Clone, Copy)]
pub(crate) struct Bufs<'a> {
    pub table: &'a [Buf],
    pub current: &'a [u8],
}

impl<'a> Bufs<'a> {
    #[inline]
    pub(crate) fn bytes(&self, buf: u32) -> &'a [u8] {
        match self.table.get(buf as usize) {
            Some(Buf::Original(o)) => o.bytes(),
            Some(Buf::Add(a)) => a.as_slice(),
            None => self.current,
        }
    }

    /// The source of `buf` when bulk reads of it bypass the cache.
    #[inline]
    pub(crate) fn direct(&self, buf: u32) -> Option<&'a Source> {
        match self.table.get(buf as usize) {
            Some(Buf::Original(o)) if o.source.has_direct() => Some(&o.source),
            _ => None,
        }
    }

    /// Whether any buffer is read with unbuffered I/O in bulk passes.
    pub(crate) fn any_direct(&self) -> bool {
        self.table
            .iter()
            .any(|b| matches!(b, Buf::Original(o) if o.source.has_direct()))
    }

    #[inline]
    pub(crate) fn piece_bytes(&self, p: &Piece) -> &'a [u8] {
        &self.bytes(p.buf())[p.start() as usize..(p.start() + p.len()) as usize]
    }

    /// Builds a piece over `buf[start..start + len]` (`0 < len <= MAX_PIECE`).
    /// Reads the bytes it needs through the mapping (interactive edits);
    /// bulk passes use [`make_piece_bulk`](Bufs::make_piece_bulk).
    pub(crate) fn make_piece(&self, buf: u32, start: u64, len: u64) -> Piece {
        debug_assert!(len > 0);
        if let Some(Buf::Original(o)) = self.table.get(buf as usize) {
            if o.source.has_direct() {
                touched(len.min(2 * DIRECT_COUNT));
            }
            // Beyond the indexed region the piece stays incomplete until
            // `refresh`, so the line count reports indexing progress.
            if len > DIRECT_COUNT || start + len > o.index.scanned() {
                let (breaks, complete, first_lf, last_cr) = o.range_breaks(start, start + len);
                return Piece::new(buf, start, len, breaks, first_lf, last_cr, complete);
            }
        }
        Piece::of_bytes(
            buf,
            start,
            &self.bytes(buf)[start as usize..(start + len) as usize],
        )
    }

    /// [`make_piece`](Bufs::make_piece) for bulk passes: for a buffer read
    /// with unbuffered I/O the bytes it needs (the whole piece if short, its
    /// edges otherwise) are read from disk, never through the mapping, so
    /// cutting millions of pieces does not fault the file into memory.
    pub(crate) fn make_piece_bulk(&self, buf: u32, start: u64, len: u64) -> Piece {
        if let Some(Buf::Original(o)) = self.table.get(buf as usize) {
            if let Some((breaks, complete, first_lf, last_cr)) =
                o.range_breaks_direct(start, start + len, DIRECT_COUNT)
            {
                return Piece::new(buf, start, len, breaks, first_lf, last_cr, complete);
            }
        }
        self.make_piece(buf, start, len)
    }

    /// Summary of the first `k` bytes of `p`.
    pub(crate) fn prefix_summary(&self, p: &Piece, k: u64) -> Summary {
        if k == 0 {
            Summary::default()
        } else if k >= p.len() {
            Summary::of(p)
        } else {
            Summary::of(&self.make_piece(p.buf(), p.start(), k))
        }
    }

    /// Offset within `p` right after its `need`-th standalone break.
    pub(crate) fn kth_break_end(&self, p: &Piece, need: u64) -> u64 {
        if self.direct(p.buf()).is_some() {
            touched(p.len().min(2 * DIRECT_COUNT));
        }
        if p.len() > DIRECT_COUNT || !p.complete() {
            if let Some(Buf::Original(o)) = self.table.get(p.buf() as usize) {
                let (a, b) = (p.start(), p.start() + p.len());
                return o.kth_break_end(a, b, need, p.complete().then_some(p.breaks()));
            }
        }
        let s = self.piece_bytes(p);
        nth_terminator_end(s, 0, need).map_or(p.len(), |e| e as u64)
    }
}

/// A tree node. All leaves are at the same depth; no node is empty.
#[derive(Clone)]
pub(crate) enum Node {
    Leaf(Vec<Piece>),
    Inner(Vec<Child>),
}

/// A child pointer with the summary of its subtree.
#[derive(Clone)]
pub(crate) struct Child {
    pub sum: Summary,
    pub node: Arc<Node>,
}

impl Node {
    fn summary(&self) -> Summary {
        match self {
            Node::Leaf(ps) => ps
                .iter()
                .fold(Summary::default(), |a, p| a.combine(Summary::of(p))),
            Node::Inner(cs) => cs.iter().fold(Summary::default(), |a, c| a.combine(c.sum)),
        }
    }

    fn count(&self) -> usize {
        match self {
            Node::Leaf(ps) => ps.len(),
            Node::Inner(cs) => cs.len(),
        }
    }

    /// Approximate heap bytes of this node alone (allocation headers
    /// included).
    fn mem(&self) -> u64 {
        const HEADER: u64 = 16 + std::mem::size_of::<Node>() as u64 + 16;
        HEADER
            + match self {
                Node::Leaf(ps) => (ps.capacity() * std::mem::size_of::<Piece>()) as u64,
                Node::Inner(cs) => (cs.capacity() * std::mem::size_of::<Child>()) as u64,
            }
    }
}

impl Child {
    fn new(node: Node) -> Child {
        Child {
            sum: node.summary(),
            node: Arc::new(node),
        }
    }

    #[inline]
    fn refresh(&mut self) {
        self.sum = self.node.summary();
    }
}

/// Approximate heap bytes per piece of a bulk-built tree (the piece plus its
/// share of leaf and inner node overhead).
const PIECE_MEM: u64 = 18;

/// Memory a subtree dropped from a tree keeps alive when another version
/// (an undo step) still shares it.
#[inline]
fn dropped_cost(c: &Child) -> u64 {
    if Arc::strong_count(&c.node) > 1 {
        u64::from(c.sum.pieces) * PIECE_MEM
    } else {
        0
    }
}

/// `Arc::make_mut`, adding to `cost` the size of the node when it has to be
/// copied because something else (an undo step, a snapshot) shares it.
#[inline]
fn make_mut<'a>(a: &'a mut Arc<Node>, cost: &mut u64) -> &'a mut Node {
    if Arc::strong_count(a) > 1 {
        *cost += a.mem();
    }
    Arc::make_mut(a)
}

/// Splits an over-full vector into near-equal parts of at most `cap`
/// elements; `v` keeps the first one, the others are returned in order.
fn split_overflow<T>(v: &mut Vec<T>, cap: usize) -> Vec<Vec<T>> {
    let n = v.len();
    if n <= cap {
        return Vec::new();
    }
    let k = n.div_ceil(cap);
    let mut parts = Vec::with_capacity(k - 1);
    for i in (1..k).rev() {
        parts.push(v.split_off(i * n / k));
    }
    parts.reverse();
    v.shrink_to_fit();
    parts
}

fn leaves(parts: Vec<Vec<Piece>>) -> Vec<Child> {
    parts
        .into_iter()
        .map(|v| Child::new(Node::Leaf(v)))
        .collect()
}

fn inners(parts: Vec<Vec<Child>>) -> Vec<Child> {
    parts
        .into_iter()
        .map(|v| Child::new(Node::Inner(v)))
        .collect()
}

/// Groups one level of nodes into parents until a single root remains.
fn build_levels(mut level: Vec<Child>) -> Option<Child> {
    while level.len() > 1 {
        let mut next = Vec::with_capacity(level.len().div_ceil(INNER_CAP));
        let mut it = level.into_iter();
        loop {
            let chunk: Vec<Child> = it.by_ref().take(INNER_CAP).collect();
            if chunk.is_empty() {
                break;
            }
            next.push(Child::new(Node::Inner(chunk)));
        }
        level = next;
    }
    level.pop()
}

/// Inserts `new` at `off` (relative to `node`); returns new right siblings
/// if the node overflowed.
fn ins(node: &mut Arc<Node>, off: u64, new: &[Piece], bufs: &Bufs, cost: &mut u64) -> Vec<Child> {
    match make_mut(node, cost) {
        Node::Leaf(ps) => {
            let mut acc = 0;
            let mut at = (ps.len(), 0);
            for (i, p) in ps.iter().enumerate() {
                if off < acc + p.len() {
                    at = (i, off - acc);
                    break;
                }
                acc += p.len();
            }
            let (mut i, k) = at;
            if k > 0 {
                let p = ps[i];
                ps[i] = bufs.make_piece(p.buf(), p.start(), k);
                ps.insert(i + 1, bufs.make_piece(p.buf(), p.start() + k, p.len() - k));
                i += 1;
            }
            ps.splice(i..i, new.iter().copied());
            leaves(split_overflow(ps, LEAF_CAP))
        }
        Node::Inner(cs) => {
            let mut acc = 0;
            let mut i = cs.len() - 1;
            for (j, c) in cs.iter().enumerate() {
                if off <= acc + c.sum.bytes {
                    i = j;
                    break;
                }
                acc += c.sum.bytes;
            }
            let extra = ins(&mut cs[i].node, off - acc, new, bufs, cost);
            cs[i].refresh();
            cs.splice(i + 1..i + 1, extra);
            inners(split_overflow(cs, INNER_CAP))
        }
    }
}

/// Merges two sibling nodes (same height) into `a`.
fn merge_into(a: &mut Child, b: Child, cost: &mut u64) {
    let b = match Arc::try_unwrap(b.node) {
        Ok(n) => n,
        Err(shared) => {
            *cost += shared.mem();
            (*shared).clone()
        }
    };
    match (make_mut(&mut a.node, cost), b) {
        (Node::Leaf(x), Node::Leaf(mut y)) => x.append(&mut y),
        (Node::Inner(x), Node::Inner(mut y)) => x.append(&mut y),
        _ => unreachable!("siblings have the same height"),
    }
    a.refresh();
}

/// Merges small neighbours around index `at` of a child list.
fn merge_small(cs: &mut Vec<Child>, at: usize, cost: &mut u64) {
    let mut i = at.saturating_sub(1);
    while i + 1 < cs.len() && i <= at + 1 {
        let (x, y) = (cs[i].node.count(), cs[i + 1].node.count());
        let cap = if matches!(*cs[i].node, Node::Leaf(_)) {
            LEAF_CAP
        } else {
            INNER_CAP
        };
        if x + y <= cap && x.min(y) < cap / 2 {
            let b = cs.remove(i + 1);
            merge_into(&mut cs[i], b, cost);
        } else {
            i += 1;
        }
    }
}

/// Removes `start..end` (relative to `node`, non-empty and inside it);
/// returns new right siblings if the node overflowed (a piece split in two).
fn rem(node: &mut Arc<Node>, start: u64, end: u64, bufs: &Bufs, cost: &mut u64) -> Vec<Child> {
    match make_mut(node, cost) {
        Node::Leaf(ps) => {
            let mut out = Vec::with_capacity(ps.len() + 1);
            let mut acc = 0;
            for p in ps.iter() {
                let (a, b) = (acc, acc + p.len());
                acc = b;
                if b <= start || a >= end {
                    out.push(*p);
                    continue;
                }
                if a < start {
                    out.push(bufs.make_piece(p.buf(), p.start(), start - a));
                }
                if end < b {
                    out.push(bufs.make_piece(p.buf(), p.start() + (end - a), b - end));
                }
            }
            *ps = out;
            leaves(split_overflow(ps, LEAF_CAP))
        }
        Node::Inner(cs) => {
            let old = std::mem::take(cs);
            let mut out = Vec::with_capacity(old.len() + 1);
            let mut junction = None;
            let mut acc = 0;
            for mut c in old {
                let (a, b) = (acc, acc + c.sum.bytes);
                acc = b;
                if b <= start || a >= end {
                    out.push(c);
                    continue;
                }
                junction.get_or_insert(out.len());
                if start <= a && b <= end {
                    *cost += dropped_cost(&c);
                    continue;
                }
                let extra = rem(&mut c.node, start.max(a) - a, end.min(b) - a, bufs, cost);
                c.refresh();
                out.push(c);
                out.extend(extra);
            }
            if let Some(j) = junction {
                merge_small(&mut out, j, cost);
            }
            *cs = out;
            inners(split_overflow(cs, INNER_CAP))
        }
    }
}

fn ext_ok(mut node: &Node, mut off: u64, buf: u32, start: u64, extra: u64) -> bool {
    loop {
        match node {
            Node::Inner(cs) => {
                let Some(c) = cs.iter().find(|c| {
                    let hit = off <= c.sum.bytes;
                    if !hit {
                        off -= c.sum.bytes;
                    }
                    hit
                }) else {
                    return false;
                };
                node = &c.node;
            }
            Node::Leaf(ps) => {
                for p in ps {
                    if off <= p.len() {
                        return off == p.len()
                            && p.buf() == buf
                            && p.start() + p.len() == start
                            && p.len() + extra <= MAX_ADD_PIECE
                            && p.complete();
                    }
                    off -= p.len();
                }
                return false;
            }
        }
    }
}

fn ext_do(node: &mut Arc<Node>, mut off: u64, add: &Piece, cost: &mut u64) {
    match make_mut(node, cost) {
        Node::Inner(cs) => {
            for c in cs.iter_mut() {
                if off <= c.sum.bytes {
                    ext_do(&mut c.node, off, add, cost);
                    c.refresh();
                    return;
                }
                off -= c.sum.bytes;
            }
        }
        Node::Leaf(ps) => {
            for p in ps.iter_mut() {
                if off <= p.len() {
                    if let Some(j) = p.join(add, MAX_ADD_PIECE) {
                        *p = j;
                    }
                    return;
                }
                off -= p.len();
            }
        }
    }
}

fn refresh_node(node: &mut Arc<Node>, bufs: &Bufs) {
    let mut ignored = 0;
    match make_mut(node, &mut ignored) {
        Node::Leaf(ps) => {
            for p in ps.iter_mut().filter(|p| !p.complete()) {
                *p = bufs.make_piece_bulk(p.buf(), p.start(), p.len());
            }
        }
        Node::Inner(cs) => {
            for c in cs.iter_mut().filter(|c| c.sum.incomplete > 0) {
                refresh_node(&mut c.node, bufs);
                c.refresh();
            }
        }
    }
}

/// A sequence of pieces. Cheap to clone (shares structure).
#[derive(Clone, Default)]
pub(crate) struct Tree {
    pub root: Option<Child>,
}

impl Tree {
    pub(crate) fn from_pieces(pieces: &[Piece]) -> Tree {
        let mut b = Builder::new(MAX_ADD_PIECE);
        for p in pieces {
            b.push(*p);
        }
        b.finish()
    }

    #[inline]
    pub(crate) fn summary(&self) -> Summary {
        self.root.as_ref().map_or(Summary::default(), |c| c.sum)
    }

    #[inline]
    pub(crate) fn len(&self) -> u64 {
        self.summary().bytes
    }

    /// Inserts `new` (in order) at byte offset `off`. Returns the bytes of
    /// nodes that had to be copied because they were shared.
    pub(crate) fn insert(&mut self, off: u64, new: &[Piece], bufs: &Bufs) -> u64 {
        let mut cost = 0;
        if new.is_empty() {
            return 0;
        }
        let Some(root) = self.root.as_mut() else {
            *self = Tree::from_pieces(new);
            return 0;
        };
        let extra = ins(&mut root.node, off, new, bufs, &mut cost);
        root.refresh();
        if !extra.is_empty() {
            let mut level = vec![self.root.take().expect("root")];
            level.extend(extra);
            self.root = build_levels(level);
        }
        cost
    }

    /// Removes `start..end`. Returns the bytes of nodes that had to be copied
    /// because they were shared.
    pub(crate) fn remove(&mut self, start: u64, end: u64, bufs: &Bufs) -> u64 {
        let mut cost = 0;
        if start >= end {
            return 0;
        }
        let Some(root) = self.root.as_mut() else {
            return 0;
        };
        if start == 0 && end >= root.sum.bytes {
            cost = dropped_cost(root);
            self.root = None;
            return cost;
        }
        let extra = rem(&mut root.node, start, end, bufs, &mut cost);
        root.refresh();
        if !extra.is_empty() {
            let mut level = vec![self.root.take().expect("root")];
            level.extend(extra);
            self.root = build_levels(level);
        }
        // Collapse single-child roots.
        while let Some(Child { node, .. }) = &self.root {
            match &**node {
                Node::Inner(cs) if cs.len() == 1 => self.root = Some(cs[0].clone()),
                _ => break,
            }
        }
        if self.root.as_ref().is_some_and(|r| r.sum.bytes == 0) {
            self.root = None;
        }
        cost
    }

    /// If the piece ending exactly at `off` is `buf[..start]`, grows it by
    /// `add` (which must be `buf[start..]`, typing coalescing). Returns the
    /// copied bytes, or `None` if not possible.
    pub(crate) fn try_extend(&mut self, off: u64, add: &Piece) -> Option<u64> {
        let root = self.root.as_mut()?;
        if !ext_ok(&root.node, off, add.buf(), add.start(), add.len()) {
            return None;
        }
        let mut cost = 0;
        ext_do(&mut root.node, off, add, &mut cost);
        root.refresh();
        Some(cost)
    }

    /// The pieces covering `start..end` (cut at both ends), or `None` if there
    /// are more than `limit`.
    pub(crate) fn range_pieces(
        &self,
        start: u64,
        end: u64,
        bufs: &Bufs,
        limit: usize,
    ) -> Option<Vec<Piece>> {
        let mut out = Vec::new();
        let (it, skip) = self.pieces_from(start);
        let mut pos = start - skip;
        for p in it {
            if pos >= end {
                break;
            }
            if out.len() == limit {
                return None;
            }
            let a = start.max(pos) - pos;
            let b = end.min(pos + p.len()) - pos;
            out.push(if a == 0 && b == p.len() {
                *p
            } else {
                bufs.make_piece(p.buf(), p.start() + a, b - a)
            });
            pos += p.len();
        }
        out.shrink_to_fit();
        Some(out)
    }

    /// Recomputes pieces whose original buffer was not fully indexed.
    pub(crate) fn refresh(&mut self, bufs: &Bufs) {
        if let Some(root) = self.root.as_mut() {
            if root.sum.incomplete > 0 {
                refresh_node(&mut root.node, bufs);
                root.refresh();
            }
        }
    }

    fn walk(&self, mut f: impl FnMut(&Node)) {
        fn go(n: &Node, f: &mut impl FnMut(&Node)) {
            f(n);
            if let Node::Inner(cs) = n {
                for c in cs {
                    go(&c.node, f);
                }
            }
        }
        if let Some(r) = &self.root {
            go(&r.node, &mut f);
        }
    }

    /// Visits every node once, skipping subtrees whose root is in `seen`
    /// (shared with a tree visited before); marks visited nodes in `seen`.
    pub(crate) fn walk_unseen(
        &self,
        seen: &mut std::collections::HashSet<usize>,
        f: &mut impl FnMut(&Piece),
    ) {
        fn go(
            n: &Arc<Node>,
            seen: &mut std::collections::HashSet<usize>,
            f: &mut impl FnMut(&Piece),
        ) {
            if !seen.insert(Arc::as_ptr(n) as usize) {
                return;
            }
            match &**n {
                Node::Leaf(ps) => ps.iter().for_each(&mut *f),
                Node::Inner(cs) => {
                    for c in cs {
                        go(&c.node, seen, f);
                    }
                }
            }
        }
        if let Some(r) = &self.root {
            go(&r.node, seen, f);
        }
    }

    /// Number of pieces (walks the nodes, not the pieces).
    pub(crate) fn piece_count(&self) -> u64 {
        let mut n = 0;
        self.walk(|node| {
            if let Node::Leaf(ps) = node {
                n += ps.len() as u64;
            }
        });
        n
    }

    /// Approximate heap bytes of all nodes (shared ones included).
    pub(crate) fn mem_bytes(&self) -> u64 {
        let mut n = 0;
        self.walk(|node| n += node.mem());
        n
    }

    /// Height (0 for an empty tree, 1 for a single leaf).
    #[cfg(test)]
    pub(crate) fn depth(&self) -> usize {
        let mut d = 0;
        let mut node = self.root.as_ref().map(|c| &*c.node);
        while let Some(n) = node {
            d += 1;
            node = match n {
                Node::Inner(cs) => Some(&*cs[0].node),
                Node::Leaf(_) => None,
            };
        }
        d
    }

    /// Checks structural invariants (tests only).
    #[cfg(test)]
    pub(crate) fn check(&self) {
        fn go(n: &Node, sum: Summary, depth: usize, leaf_depth: &mut Option<usize>) {
            assert_eq!(n.summary(), sum, "cached summary");
            assert!(n.count() > 0, "empty node");
            match n {
                Node::Leaf(ps) => {
                    assert!(ps.len() <= LEAF_CAP);
                    assert_eq!(
                        *leaf_depth.get_or_insert(depth),
                        depth,
                        "leaves at different depths"
                    );
                }
                Node::Inner(cs) => {
                    assert!(cs.len() <= INNER_CAP);
                    for c in cs {
                        go(&c.node, c.sum, depth + 1, leaf_depth);
                    }
                }
            }
        }
        if let Some(r) = &self.root {
            go(&r.node, r.sum, 0, &mut None);
        }
    }

    /// Visits pieces in document order.
    #[cfg(test)]
    pub(crate) fn for_each_piece(&self, f: impl FnMut(&Piece)) {
        self.pieces_from(0).0.for_each(f);
    }

    /// Iterator over the pieces from the one containing byte `off` (empty if
    /// `off >= len`), and the offset of `off` inside that first piece.
    pub(crate) fn pieces_from(&self, mut off: u64) -> (Pieces<'_>, u64) {
        let mut it = Pieces {
            stack: Vec::new(),
            leaf: &[],
            idx: 0,
        };
        let Some(root) = &self.root else {
            return (it, 0);
        };
        if off >= root.sum.bytes {
            return (it, 0);
        }
        let mut node: &Node = &root.node;
        loop {
            match node {
                Node::Inner(cs) => {
                    let mut i = 0;
                    while off >= cs[i].sum.bytes {
                        off -= cs[i].sum.bytes;
                        i += 1;
                    }
                    it.stack.push((cs, i + 1));
                    node = &cs[i].node;
                }
                Node::Leaf(ps) => {
                    let mut i = 0;
                    while off >= ps[i].len() {
                        off -= ps[i].len();
                        i += 1;
                    }
                    it.leaf = ps;
                    it.idx = i;
                    return (it, off);
                }
            }
        }
    }
}

/// Iterator over the pieces of a tree, in order.
pub(crate) struct Pieces<'a> {
    stack: Vec<(&'a [Child], usize)>,
    leaf: &'a [Piece],
    idx: usize,
}

impl<'a> Pieces<'a> {
    fn descend(&mut self, mut node: &'a Node) {
        loop {
            match node {
                Node::Inner(cs) => {
                    self.stack.push((cs, 1));
                    node = &cs[0].node;
                }
                Node::Leaf(ps) => {
                    self.leaf = ps;
                    self.idx = 0;
                    return;
                }
            }
        }
    }
}

impl<'a> Iterator for Pieces<'a> {
    type Item = &'a Piece;

    #[inline]
    fn next(&mut self) -> Option<&'a Piece> {
        loop {
            if let Some(p) = self.leaf.get(self.idx) {
                self.idx += 1;
                return Some(p);
            }
            loop {
                let top = self.stack.last_mut()?;
                if top.1 < top.0.len() {
                    let n: &'a Node = &top.0[top.1].node;
                    top.1 += 1;
                    self.descend(n);
                    break;
                }
                self.stack.pop();
            }
        }
    }
}

/// Builds a tree bottom-up from pieces pushed in document order, joining
/// contiguous pieces of the same buffer (up to `join_limit` bytes).
pub(crate) struct Builder {
    leaves: Vec<Child>,
    cur: Vec<Piece>,
    join_limit: u64,
}

impl Builder {
    pub(crate) fn new(join_limit: u64) -> Builder {
        Builder {
            leaves: Vec::new(),
            cur: Vec::with_capacity(LEAF_CAP),
            join_limit,
        }
    }

    #[inline]
    pub(crate) fn push(&mut self, p: Piece) {
        if let Some(last) = self.cur.last_mut() {
            if let Some(j) = last.join(&p, self.join_limit) {
                *last = j;
                return;
            }
        }
        if self.cur.len() == LEAF_CAP {
            let full = std::mem::replace(&mut self.cur, Vec::with_capacity(LEAF_CAP));
            self.leaves.push(Child::new(Node::Leaf(full)));
        }
        self.cur.push(p);
    }

    pub(crate) fn finish(mut self) -> Tree {
        if !self.cur.is_empty() {
            self.cur.shrink_to_fit();
            self.leaves.push(Child::new(Node::Leaf(self.cur)));
        }
        Tree {
            root: build_levels(self.leaves),
        }
    }
}

/// Copies the pieces of an old tree into a [`Builder`], with ranges skipped
/// (replaced) and new pieces pushed in between: the bulk "replace all".
pub(crate) struct Splicer<'a> {
    old: Pieces<'a>,
    cur: Option<&'a Piece>,
    /// Document offset of `cur`.
    base: u64,
    /// Offset up to which the old content has been consumed.
    pos: u64,
    pub out: Builder,
}

impl<'a> Splicer<'a> {
    pub(crate) fn new(old: &'a Tree) -> Splicer<'a> {
        let mut it = old.pieces_from(0).0;
        let cur = it.next();
        Splicer {
            old: it,
            cur,
            base: 0,
            pos: 0,
            out: Builder::new(MAX_ADD_PIECE),
        }
    }

    /// Copies the old content `pos..to`.
    pub(crate) fn copy_to(&mut self, to: u64, bufs: &Bufs) {
        self.copy_inner(to, bufs, None);
    }

    /// [`copy_to`](Splicer::copy_to) when the document bytes
    /// `hay_start..hay_start + hay.len()` are in hand (the window a bulk
    /// scan just read): pieces cut inside it get their line-break counts
    /// from these bytes instead of reading the buffers again.
    pub(crate) fn copy_to_with(&mut self, to: u64, bufs: &Bufs, hay: &[u8], hay_start: u64) {
        self.copy_inner(to, bufs, Some((hay, hay_start)));
    }

    /// Offset up to which the old content has been consumed.
    pub(crate) fn pos(&self) -> u64 {
        self.pos
    }

    fn copy_inner(&mut self, to: u64, bufs: &Bufs, hay: Option<(&[u8], u64)>) {
        while self.pos < to {
            let Some(p) = self.cur else { return };
            let end = self.base + p.len();
            if end <= self.pos {
                self.base = end;
                self.cur = self.old.next();
                continue;
            }
            let a = self.pos - self.base;
            let b = to.min(end) - self.base;
            let (da, db) = (self.base + a, self.base + b);
            self.out.push(match hay {
                _ if a == 0 && b == p.len() => *p,
                Some((h, hs)) if da >= hs && db <= hs + h.len() as u64 => Piece::of_bytes(
                    p.buf(),
                    p.start() + a,
                    &h[(da - hs) as usize..(db - hs) as usize],
                ),
                _ => bufs.make_piece_bulk(p.buf(), p.start() + a, b - a),
            });
            self.pos = self.base + b;
        }
    }

    /// Skips (deletes) the old content up to `to`.
    pub(crate) fn skip_to(&mut self, to: u64) {
        self.pos = self.pos.max(to);
    }

    pub(crate) fn finish(mut self, len: u64, bufs: &Bufs) -> Tree {
        self.copy_to(len, bufs);
        self.out.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            if n == 0 {
                0
            } else {
                self.next() % n
            }
        }
    }

    fn text(t: &Tree, bufs: &Bufs) -> Vec<u8> {
        let mut v = Vec::new();
        t.for_each_piece(|p| v.extend_from_slice(bufs.piece_bytes(p)));
        v
    }

    fn breaks(s: &[u8]) -> u64 {
        count_terminators(s, 0, s.len())
    }

    #[test]
    fn piece_is_16_bytes_and_roundtrips_fields() {
        assert_eq!(std::mem::size_of::<Piece>(), 16);
        let p = Piece::new(
            MAX_BUFS as u32 - 1,
            MAX_OFFSET - MAX_PIECE,
            MAX_PIECE,
            MAX_PIECE,
            true,
            false,
            true,
        );
        assert_eq!(
            (p.buf(), p.start(), p.len(), p.breaks()),
            (
                MAX_BUFS as u32 - 1,
                MAX_OFFSET - MAX_PIECE,
                MAX_PIECE,
                MAX_PIECE
            )
        );
        assert!(p.first_lf() && !p.last_cr() && p.complete());
        let q = Piece::new(3, 7, 1, 0, false, true, false);
        assert!(!q.first_lf() && q.last_cr() && !q.complete());
    }

    /// Random inserts/removes on a tree vs a `Vec<u8>` model, keeping old
    /// versions (snapshots / undo roots) and checking they never change.
    #[test]
    fn randomized_against_vec_model_with_snapshots() {
        for seed in 1..=8u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            // One add buffer holding random text; pieces point into it.
            let alphabet = b"ab\r\n x";
            let data: Vec<u8> = (0..200_000)
                .map(|_| alphabet[rng.below(6) as usize])
                .collect();
            let table = [Buf::Add(Arc::from(data.clone()))];
            let bufs = Bufs {
                table: &table,
                current: &[],
            };
            let mut t = Tree::default();
            let mut model: Vec<u8> = Vec::new();
            let mut versions: Vec<(Tree, Vec<u8>)> = Vec::new();
            for step in 0..3000 {
                match rng.below(10) {
                    0..=5 => {
                        let at = rng.below(model.len() as u64 + 1);
                        let mut new = Vec::new();
                        let mut ins = Vec::new();
                        for _ in 0..1 + rng.below(if step % 50 == 0 { 300 } else { 3 }) {
                            let s = rng.below(data.len() as u64 - 40);
                            let l = 1 + rng.below(30);
                            new.push(bufs.make_piece(0, s, l));
                            ins.extend_from_slice(&data[s as usize..(s + l) as usize]);
                        }
                        t.insert(at, &new, &bufs);
                        model.splice(at as usize..at as usize, ins);
                    }
                    6..=8 => {
                        let a = rng.below(model.len() as u64 + 1);
                        let b = (a + rng.below(if step % 40 == 0 { 5000 } else { 60 }))
                            .min(model.len() as u64);
                        t.remove(a, b, &bufs);
                        model.drain(a as usize..b as usize);
                    }
                    _ => versions.push((t.clone(), model.clone())),
                }
                t.check();
                let s = t.summary();
                assert_eq!(s.bytes, model.len() as u64);
                assert_eq!(s.breaks, breaks(&model), "seed {seed} step {step}");
                if step % 97 == 0 {
                    assert_eq!(text(&t, &bufs), model);
                    // Iteration from an offset.
                    if !model.is_empty() {
                        let off = rng.below(model.len() as u64);
                        let (it, skip) = t.pieces_from(off);
                        let mut v = Vec::new();
                        for p in it {
                            v.extend_from_slice(bufs.piece_bytes(p));
                        }
                        assert_eq!(&v[skip as usize..], &model[off as usize..]);
                    }
                }
            }
            for (old, m) in &versions {
                old.check();
                assert_eq!(&text(old, &bufs), m, "old versions are immutable");
            }
            assert!(t.depth() <= 6, "depth {}", t.depth());
        }
    }

    #[test]
    fn bulk_build_and_typing_extension() {
        let data: Vec<u8> = b"hello\r\nworld\n".repeat(10_000);
        let table = [Buf::Add(Arc::from(data.clone()))];
        let bufs = Bufs {
            table: &table,
            current: &[],
        };
        // Contiguous pieces are joined up to the limit.
        let pieces: Vec<Piece> = (0..data.len() as u64)
            .step_by(13)
            .map(|s| bufs.make_piece(0, s, 13))
            .collect();
        let t = Tree::from_pieces(&pieces);
        t.check();
        assert_eq!(t.piece_count(), (data.len() as u64).div_ceil(MAX_ADD_PIECE));
        assert_eq!(text(&t, &bufs), data);
        assert_eq!(t.summary().breaks, 20_000);
        // Non-contiguous pieces (every other line) are kept apart, many leaves.
        let pieces: Vec<Piece> = (0..data.len() as u64)
            .step_by(26)
            .map(|s| bufs.make_piece(0, s, 7))
            .collect();
        let t = Tree::from_pieces(&pieces);
        t.check();
        assert_eq!(t.piece_count(), pieces.len() as u64);
        assert!(t.depth() >= 2);
        assert_eq!(t.summary().breaks, pieces.len() as u64);
        // Typing extension.
        let mut t = Tree::from_pieces(&[bufs.make_piece(0, 0, 3)]);
        assert_eq!(t.try_extend(3, &bufs.make_piece(0, 3, 2)), Some(0));
        assert_eq!(t.piece_count(), 1);
        assert_eq!(text(&t, &bufs), b"hello");
        assert_eq!(
            t.try_extend(3, &bufs.make_piece(0, 5, 1)),
            None,
            "not at the end of the piece"
        );
        let snap = t.clone();
        let cost = t.try_extend(5, &bufs.make_piece(0, 5, 2)).unwrap();
        assert!(cost > 0, "a shared leaf is copied");
        assert_eq!(text(&t, &bufs), b"hello\r\n");
        assert_eq!(t.summary().breaks, 1);
        assert_eq!(text(&snap, &bufs), b"hello");
    }

    #[test]
    fn splicer_replaces_ranges_with_one_shared_span() {
        let data: Vec<u8> = b"ab-cd-ef-".repeat(1000);
        let table = [
            Buf::Add(Arc::from(data.clone())),
            Buf::Add(Arc::new(b"++".to_vec())),
        ];
        let bufs = Bufs {
            table: &table,
            current: &[],
        };
        let old = Tree::from_pieces(&[bufs.make_piece(0, 0, data.len() as u64)]);
        let rep = bufs.make_piece(1, 0, 2);
        let mut sp = Splicer::new(&old);
        let mut expect = Vec::new();
        let mut last = 0;
        for (i, _) in data.iter().enumerate().filter(|(_, &c)| c == b'-') {
            sp.copy_to(i as u64, &bufs);
            sp.out.push(rep);
            sp.skip_to(i as u64 + 1);
            expect.extend_from_slice(&data[last..i]);
            expect.extend_from_slice(b"++");
            last = i + 1;
        }
        expect.extend_from_slice(&data[last..]);
        let t = sp.finish(old.len(), &bufs);
        t.check();
        assert_eq!(text(&t, &bufs), expect);
        // Every inserted piece points at the same bytes.
        let mut reps = 0;
        t.for_each_piece(|p| {
            if p.buf() == 1 {
                assert_eq!((p.start(), p.len()), (0, 2));
                reps += 1;
            }
        });
        assert_eq!(reps, 3000);
        assert_eq!(t.piece_count(), 6000);
    }
}
