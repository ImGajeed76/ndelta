//! The block writer of the zlib-exact deflate: symbol tallies, Huffman trees built the way
//! zlib's `trees.c` builds them (its heap order and tie-breaking by subtree depth, its fix-up
//! of codes longer than allowed), the choice between stored, fixed and dynamic coding, and
//! the bits.

// The tables are built in `const` code from values that fit; the block sizes too.
#![allow(clippy::cast_possible_truncation)]

use alloc::vec::Vec;

/// Literal/length symbols (256 literals, end of block, 29 lengths).
const L_CODES: usize = 286;
const D_CODES: usize = 30;
const BL_CODES: usize = 19;
const END_BLOCK: usize = 256;
/// Nodes of the largest tree (leaves and internal ones), and the heap's size.
const HEAP_SIZE: usize = 2 * L_CODES + 1;
const MAX_BITS: usize = 15;
const MAX_BL_BITS: usize = 7;

pub(crate) const EXTRA_LBITS: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
pub(crate) const EXTRA_DBITS: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13,
];
const EXTRA_BLBITS: [u8; 19] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 3, 7];
const BL_ORDER: [usize; 19] = crate::inflate::CL_ORDER;

/// The length code (0–28) of each match length minus 3, the code of 258 being 28 (not 27
/// with five extra bits), and the first length minus 3 of each code.
pub(crate) const LENGTH_CODE: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut len = 0;
    let mut code = 0;
    while code < 28 {
        let mut n = 0;
        while n < 1 << EXTRA_LBITS[code] {
            t[len] = code as u8;
            len += 1;
            n += 1;
        }
        code += 1;
    }
    t[255] = 28;
    t
};
pub(crate) const BASE_LENGTH: [u16; 29] = {
    let mut t = [0u16; 29];
    let mut len = 0u16;
    let mut code = 0;
    while code < 28 {
        t[code] = len;
        len += 1 << EXTRA_LBITS[code];
        code += 1;
    }
    t[28] = 255;
    t
};
/// Distance codes of distances minus 1: below 256 directly, above by their top bits (`>> 7`,
/// at 256 on).
const DIST_CODE: [u8; 512] = {
    let mut t = [0u8; 512];
    let mut dist = 0;
    let mut code = 0;
    while code < 16 {
        let mut n = 0;
        while n < 1 << EXTRA_DBITS[code] {
            t[dist] = code as u8;
            dist += 1;
            n += 1;
        }
        code += 1;
    }
    dist >>= 7;
    while code < D_CODES {
        let mut n = 0;
        while n < 1 << (EXTRA_DBITS[code] - 7) {
            t[256 + dist] = code as u8;
            dist += 1;
            n += 1;
        }
        code += 1;
    }
    t
};
pub(crate) const BASE_DIST: [u16; 30] = {
    let mut t = [0u16; 30];
    let mut dist = 0u32;
    let mut code = 0;
    while code < D_CODES {
        t[code] = dist as u16;
        dist += 1 << EXTRA_DBITS[code];
        code += 1;
    }
    t
};

/// The code of distance minus 1 `dist` (below 32768; the top bits taken modulo 256, a no-op).
pub(crate) const fn dist_code(dist: usize) -> usize {
    if dist < 256 { DIST_CODE[dist] as usize } else { DIST_CODE[256 + (dist >> 7) % 256] as usize }
}

/// The first `len` bits of `code` reversed.
pub(crate) const fn reverse(code: u16, len: usize) -> u16 {
    code.reverse_bits() >> (16 - len)
}

/// Codes (reversed, ready to send) of the lengths `len` given the count of each length.
const fn codes<const N: usize>(len: &[u8; N], count: &[u16; MAX_BITS + 1], max_code: usize) -> [u16; N] {
    let mut next = [0u16; MAX_BITS + 1];
    let mut code = 0u16;
    let mut bits = 1;
    while bits <= MAX_BITS {
        code = (code + count[bits - 1]) << 1;
        next[bits] = code;
        bits += 1;
    }
    let mut out = [0u16; N];
    let mut n = 0;
    while n <= max_code && n < N {
        let l = len[n] as usize;
        if l != 0 {
            out[n] = reverse(next[l % 16], l);
            next[l] += 1;
        }
        n += 1;
    }
    out
}

/// The fixed literal/length code: lengths and codes of all 288 symbols (286 and 287 take
/// part in making it canonical).
pub(crate) const STATIC_LLEN: [u8; 288] = {
    let mut t = [8u8; 288];
    let mut n = 144;
    while n < 256 {
        t[n] = 9;
        n += 1;
    }
    while n < 280 {
        t[n] = 7;
        n += 1;
    }
    t
};
pub(crate) const STATIC_LCODE: [u16; 288] = {
    let mut count = [0u16; MAX_BITS + 1];
    count[7] = 24;
    count[8] = 152;
    count[9] = 112;
    codes(&STATIC_LLEN, &count, 287)
};
pub(crate) const STATIC_DLEN: [u8; 30] = [5; 30];
pub(crate) const STATIC_DCODE: [u16; 30] = {
    let mut t = [0u16; 30];
    let mut n = 0;
    while n < 30 {
        t[n] = reverse(n as u16, 5);
        n += 1;
    }
    t
};

/// Bits written least significant first.
#[derive(Default)]
pub(crate) struct BitWriter {
    pub(crate) out: Vec<u8>,
    buf: u64,
    n: u32,
    /// Whether a block was left out: `out` could not grow ([`BitWriter::room`]).
    pub(crate) full: bool,
}

impl BitWriter {
    /// Appends the `count` (at most 32) low bits of `value`.
    #[inline(always)]
    #[allow(clippy::disallowed_methods)] // within the room `BitWriter::room` made for the block (C17, C18 item 6)
    pub(crate) fn put(&mut self, value: u32, count: u32) {
        self.buf |= u64::from(value) << self.n;
        self.n += count;
        if self.n >= 32 {
            #[allow(clippy::cast_possible_truncation)]
            self.out.extend_from_slice(&(self.buf as u32).to_le_bytes());
            self.buf >>= 32;
            self.n -= 32;
        }
    }

    /// Bits written so far past the last whole byte (all a stored block's padding needs: the
    /// bits in all, 8 times the bytes, overflowed past 512 MiB on 32-bit targets, C17).
    #[cfg(feature = "correct")]
    pub(crate) fn bits_in_byte(&self) -> usize {
        self.n as usize % 8
    }

    /// A writer whose first `bit` (below 8) bits are already taken: zero bits for the byte it
    /// shares with what comes before.
    pub(crate) fn starting_at(bit: u32) -> Self {
        Self { out: Vec::new(), buf: 0, n: bit, full: false }
    }

    /// Makes room for `n` bytes more where the writes' own doubling would ask for more than a
    /// `Vec` holds (past half of that: 1 GiB on 32-bit targets, where it panicked, "capacity
    /// overflow", C17), as [`crate::make_room`] does; below that the writes grow `out` as before.
    /// False (and `full` set) where it cannot grow: the block is then not written.
    pub(crate) fn room(&mut self, n: usize) -> bool {
        let out = &mut self.out;
        if out.capacity() - out.len() < n && out.capacity() > isize::MAX.unsigned_abs() / 2 && crate::make_room(out, n).is_none() {
            self.full = true;
        }
        !self.full
    }

    /// The bytes written.
    ///
    /// # Panics
    /// If a block was left out ([`BitWriter::room`]): the stream cannot be held.
    pub(crate) fn bytes(&mut self) -> Vec<u8> {
        assert!(!self.full, "deflate stream past what memory or a Vec holds");
        core::mem::take(&mut self.out)
    }

    /// Whether the bits written so far end at a byte boundary.
    pub(crate) fn aligned(&self) -> bool {
        self.n.is_multiple_of(8)
    }

    /// Pads with zero bits to a byte boundary.
    #[allow(clippy::disallowed_methods)] // within the room `BitWriter::room` made for the block (C17, C18 item 6)
    pub(crate) fn align(&mut self) {
        while self.n > 0 {
            #[allow(clippy::cast_possible_truncation)]
            self.out.push(self.buf as u8);
            self.buf >>= 8;
            self.n = self.n.saturating_sub(8);
        }
        self.buf = 0;
    }
}

/// One Huffman tree being built: per node its frequency, parent, code length and code. Room
/// for the largest tree's nodes in each, so that symbols index them without a check.
struct Tree {
    freq: [u32; HEAP_SIZE],
    dad: [u16; HEAP_SIZE],
    len: [u16; HEAP_SIZE],
    code: [u16; HEAP_SIZE],
    /// The largest symbol with a nonzero frequency (after `build`).
    max_code: usize,
    elems: usize,
    max_length: usize,
    extra: &'static [u8],
    extra_base: usize,
    /// The fixed code's lengths, for the cost of the block with it.
    fixed: Option<&'static [u8]>,
}

impl Tree {
    fn new(elems: usize, max_length: usize, extra: &'static [u8], extra_base: usize, fixed: Option<&'static [u8]>) -> Self {
        Self {
            freq: [0; HEAP_SIZE],
            dad: [0; HEAP_SIZE],
            len: [0; HEAP_SIZE],
            code: [0; HEAP_SIZE],
            max_code: 0,
            elems,
            max_length,
            extra,
            extra_base,
            fixed,
        }
    }
}

/// How a block is coded, and its bits (zlib's `opt_len` and `static_len`, which count every
/// bit the block writes but its 3-bit header; a stored block's depend on where it starts).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Choice {
    Stored,
    Fixed(u64),
    /// And the last code length code sent (`max_blindex`).
    Dynamic(u64, usize),
}

/// GNU gzip's early end of a block (its `ct_tally`): after every 4096 symbols, when fewer than
/// half of them are copies and a bound of the block's coded size (8 bits a symbol, 5 plus the
/// extra bits a distance) is below half of the `in_length` plain bytes it covers.
pub(crate) fn gzip_stop(symbols: usize, dist_freq: &[u32], in_length: usize) -> bool {
    if !symbols.is_multiple_of(4096) {
        return false;
    }
    let (mut bits, mut copies) = (symbols as u64 * 8, 0u64);
    for (&f, &extra) in dist_freq.iter().zip(&EXTRA_DBITS) {
        bits += u64::from(f) * (5 + u64::from(extra));
        copies += u64::from(f);
    }
    copies < symbols as u64 / 2 && bits >> 3 < in_length as u64 / 2
}

/// A node in zlib's heap, ordered by frequency, then depth: the node number in the low 16 bits.
const fn entry(freq: u32, depth: u8, node: usize) -> u64 {
    (freq as u64) << 24 | (depth as u64) << 16 | node as u64
}

/// zlib's tree building state and the block's bits it counts.
struct Builder {
    /// zlib's heap: in `1..=heap_len` [`entry`]s, from `heap_max` on the nodes in order.
    heap: [u64; HEAP_SIZE + 1],
    heap_len: usize,
    heap_max: usize,
    bl_count: [u16; MAX_BITS + 1],
    /// Bits of the block with its own codes and with the fixed ones (zlib's `opt_len` and
    /// `static_len`; wrapping as zlib's unsigned longs do).
    opt_len: u64,
    static_len: u64,
}

/// The block being collected and the stream written so far.
pub(crate) struct Blocks {
    lit: Tree,
    dist: Tree,
    bl: Tree,
    /// Symbols of the block: (distance, literal or length minus 3), distance 0 for literals.
    syms: Vec<(u16, u8)>,
    /// The block ends when it holds this many symbols.
    sym_end: usize,
    builder: Builder,
    /// Whether the stream is stored (level 0): no trees are built.
    stored_only: bool,
    fixed_strategy: bool,
    pub(crate) bits: BitWriter,
}

impl Blocks {
    /// Blocks of at most `lit_bufsize - 1` symbols.
    #[allow(clippy::disallowed_methods)] // the symbol buffer: `lit_bufsize` (64 Ki) at most
    pub(crate) fn new(lit_bufsize: usize, stored_only: bool, fixed_strategy: bool) -> Self {
        let mut b = Self {
            lit: Tree::new(L_CODES, MAX_BITS, &EXTRA_LBITS, END_BLOCK + 1, Some(&STATIC_LLEN)),
            dist: Tree::new(D_CODES, MAX_BITS, &EXTRA_DBITS, 0, Some(&STATIC_DLEN)),
            bl: Tree::new(BL_CODES, MAX_BL_BITS, &EXTRA_BLBITS, 0, None),
            syms: Vec::with_capacity(lit_bufsize),
            sym_end: lit_bufsize - 1,
            builder: Builder { heap: [0; HEAP_SIZE + 1], heap_len: 0, heap_max: 0, bl_count: [0; MAX_BITS + 1], opt_len: 0, static_len: 0 },
            stored_only,
            fixed_strategy,
            bits: BitWriter::default(),
        };
        b.init_block();
        b
    }

    pub(crate) fn init_block(&mut self) {
        self.lit.freq[..L_CODES].fill(0);
        self.dist.freq[..D_CODES].fill(0);
        self.bl.freq[..BL_CODES].fill(0);
        self.lit.freq[END_BLOCK] = 1;
        self.builder.opt_len = 0;
        self.builder.static_len = 0;
        self.syms.clear();
    }

    /// Tallies a literal; whether the block is full.
    #[inline(always)]
    #[allow(clippy::disallowed_methods)] // the symbol buffer: `lit_bufsize` (64 Ki) at most, a block ending when it is full
    pub(crate) fn literal(&mut self, byte: u8) -> bool {
        self.syms.push((0, byte));
        self.lit.freq[usize::from(byte)] += 1;
        self.syms.len() == self.sym_end
    }

    /// Tallies a match of `len` (3–258) at `dist`; whether the block is full.
    #[inline(always)]
    #[allow(clippy::disallowed_methods)] // the symbol buffer: `lit_bufsize` (64 Ki) at most, a block ending when it is full
    pub(crate) fn copy(&mut self, dist: usize, len: usize) -> bool {
        #[allow(clippy::cast_possible_truncation)]
        self.syms.push((dist as u16, (len - 3) as u8));
        self.lit.freq[usize::from(LENGTH_CODE[(len - 3) % 256]) + END_BLOCK + 1] += 1;
        self.dist.freq[dist_code(dist - 1)] += 1;
        self.syms.len() == self.sym_end
    }

    /// Whether GNU gzip ends the block here, `in_length` plain bytes after its start.
    pub(crate) fn gzip_stop(&self, in_length: usize) -> bool {
        gzip_stop(self.syms.len(), &self.dist.freq[..D_CODES], in_length)
    }

    /// GNU gzip's padding after a block at a sync point: an empty stored block unless the
    /// stream is at a byte boundary.
    pub(crate) fn gzip_pad(&mut self) {
        if !self.bits.aligned() {
            self.stored_block(&[], false);
        }
    }

    /// Whether the block holds any symbols.
    pub(crate) fn pending(&self) -> bool {
        !self.syms.is_empty()
    }

}

/// A heap slot (at most `HEAP_SIZE`) and a tree node (below it), clamped (a no-op) so that
/// none needs a bounds check.
const fn slot(k: usize) -> usize {
    if k < HEAP_SIZE { k } else { HEAP_SIZE }
}

const fn nd(n: usize) -> usize {
    if n < HEAP_SIZE { n } else { HEAP_SIZE - 1 }
}

impl Builder {
    fn down_heap(&mut self, mut k: usize) {
        // zlib's `smaller`: frequency, then depth, no greater (the node numbers below them
        // left out of the comparison).
        let smaller = |a: u64, b: u64| a <= b | 0xffff;
        let v = self.heap[slot(k)];
        let mut j = k << 1;
        while j <= self.heap_len {
            if j < self.heap_len && smaller(self.heap[slot(j + 1)], self.heap[slot(j)]) {
                j += 1;
            }
            if smaller(v, self.heap[slot(j)]) {
                break;
            }
            self.heap[slot(k)] = self.heap[slot(j)];
            k = j;
            j <<= 1;
        }
        self.heap[slot(k)] = v;
    }

    /// Builds `tree`'s code from its frequencies, adding its cost to the block's.
    fn build(&mut self, tree: &mut Tree) {
        self.heap_len = 0;
        self.heap_max = HEAP_SIZE;
        let mut max_code: isize = -1;
        for n in 0..tree.elems {
            if tree.freq[nd(n)] == 0 {
                tree.len[nd(n)] = 0;
            } else {
                self.heap_len += 1;
                self.heap[slot(self.heap_len)] = entry(tree.freq[nd(n)], 0, n);
                #[allow(clippy::cast_possible_wrap)]
                {
                    max_code = n as isize;
                }
            }
        }
        // At least two codes: zlib adds symbol 0 or 1 (or 2) with a frequency of one.
        while self.heap_len < 2 {
            let node = if max_code < 2 {
                max_code += 1;
                max_code.unsigned_abs()
            } else {
                0
            };
            self.heap_len += 1;
            self.heap[slot(self.heap_len)] = entry(1, 0, node);
            tree.freq[nd(node)] = 1;
            self.opt_len = self.opt_len.wrapping_sub(1);
            if let Some(fixed) = tree.fixed {
                self.static_len = self.static_len.wrapping_sub(fixed.get(node).map_or(0, |&l| u64::from(l)));
            }
        }
        tree.max_code = max_code.unsigned_abs();
        for n in (1..=self.heap_len / 2).rev() {
            self.down_heap(n);
        }
        let mut node = tree.elems;
        #[allow(clippy::cast_possible_truncation)]
        loop {
            let a = self.heap[1];
            self.heap[1] = self.heap[slot(self.heap_len)];
            self.heap_len -= 1;
            self.down_heap(1);
            let b = self.heap[1];
            let (n, m) = (a as u16, b as u16);
            self.heap_max -= 1;
            self.heap[slot(self.heap_max)] = u64::from(n);
            self.heap_max -= 1;
            self.heap[slot(self.heap_max)] = u64::from(m);
            let (n, m) = (usize::from(n), usize::from(m));
            tree.freq[nd(node)] = tree.freq[nd(n)] + tree.freq[nd(m)];
            let depth = ((a >> 16) as u8).max((b >> 16) as u8) + 1;
            tree.dad[nd(n)] = node as u16;
            tree.dad[nd(m)] = node as u16;
            self.heap[1] = entry(tree.freq[nd(node)], depth, node);
            node += 1;
            self.down_heap(1);
            if self.heap_len < 2 {
                break;
            }
        }
        self.heap_max -= 1;
        self.heap[slot(self.heap_max)] = self.heap[1] & 0xffff;
        self.bit_lengths(tree);
        let mut count = [0u16; MAX_BITS + 1];
        count.copy_from_slice(&self.bl_count);
        let mut next = [0u16; MAX_BITS + 1];
        let mut code = 0u16;
        for bits in 1..=MAX_BITS {
            code = (code + count[bits - 1]) << 1;
            next[bits] = code;
        }
        for n in 0..=tree.max_code {
            let l = usize::from(tree.len[nd(n)]);
            if l != 0 {
                tree.code[nd(n)] = reverse(next[l % 16], l);
                next[l % 16] += 1;
            }
        }
    }

    /// Code lengths from the tree's shape, limited to `max_length` as zlib limits them.
    fn bit_lengths(&mut self, tree: &mut Tree) {
        self.bl_count = [0; MAX_BITS + 1];
        #[allow(clippy::cast_possible_truncation)]
        let node = |e: u64| e as usize;
        tree.len[nd(node(self.heap[slot(self.heap_max)]))] = 0;
        let mut overflow = 0i32;
        let mut h = self.heap_max + 1;
        while h < HEAP_SIZE {
            let n = node(self.heap[slot(h)]);
            h += 1;
            let mut bits = usize::from(tree.len[nd(usize::from(tree.dad[nd(n)]))]) + 1;
            if bits > tree.max_length {
                bits = tree.max_length;
                overflow += 1;
            }
            #[allow(clippy::cast_possible_truncation)]
            {
                tree.len[nd(n)] = bits as u16;
            }
            if n > tree.max_code {
                continue;
            }
            self.bl_count[bits % 16] += 1;
            let xbits = n.checked_sub(tree.extra_base).and_then(|k| tree.extra.get(k)).map_or(0, |&x| usize::from(x));
            let f = u64::from(tree.freq[nd(n)]);
            self.opt_len = self.opt_len.wrapping_add(f * (bits + xbits) as u64);
            if let Some(fixed) = tree.fixed {
                self.static_len = self.static_len.wrapping_add(f * (fixed.get(n).map_or(0, |&l| usize::from(l)) + xbits) as u64);
            }
        }
        if overflow == 0 {
            return;
        }
        // Move leaves down from the deepest lengths that are too long, a pair at a time.
        while overflow > 0 {
            let mut bits = tree.max_length - 1;
            while self.bl_count[bits % 16] == 0 {
                bits -= 1;
            }
            self.bl_count[bits % 16] -= 1;
            self.bl_count[(bits + 1) % 16] += 2;
            self.bl_count[tree.max_length % 16] -= 1;
            overflow -= 2;
        }
        // Lengths again, in order of increasing frequency.
        let mut h = HEAP_SIZE;
        for bits in (1..=tree.max_length).rev() {
            let mut n = self.bl_count[bits % 16];
            while n != 0 {
                h -= 1;
                let m = node(self.heap[slot(h)]);
                if m > tree.max_code {
                    continue;
                }
                if usize::from(tree.len[nd(m)]) != bits {
                    let diff = (bits as u64).wrapping_sub(u64::from(tree.len[nd(m)]));
                    self.opt_len = self.opt_len.wrapping_add(diff.wrapping_mul(u64::from(tree.freq[nd(m)])));
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        tree.len[nd(m)] = bits as u16;
                    }
                }
                n -= 1;
            }
        }
    }
}

impl Blocks {
    /// Counts the code-length symbols of a tree's lengths into the bit-length tree.
    fn scan(&mut self, lit: bool) {
        let tree = if lit { &self.lit } else { &self.dist };
        let freq = &mut self.bl.freq;
        for run in runs(&tree.len, tree.max_code) {
            match run {
                Run::Each(l, count) => freq[usize::from(l)] += count,
                Run::Repeat(l, _, first) => {
                    if first {
                        freq[usize::from(l)] += 1;
                    }
                    freq[16] += 1;
                }
                Run::Zeros(count) => freq[if count <= 10 { 17 } else { 18 }] += 1,
            }
        }
    }

    /// Sends a tree's lengths with the bit-length code.
    fn send_lengths(&mut self, lit: bool) {
        let tree = if lit { &self.lit } else { &self.dist };
        let (code, len) = (&self.bl.code, &self.bl.len);
        let bits = &mut self.bits;
        let send = |out: &mut BitWriter, sym: usize| out.put(u32::from(code[sym]), u32::from(len[sym]));
        for run in runs(&tree.len, tree.max_code) {
            match run {
                Run::Each(l, count) => {
                    for _ in 0..count {
                        send(bits, usize::from(l));
                    }
                }
                Run::Repeat(l, count, first) => {
                    if first {
                        send(bits, usize::from(l));
                    }
                    send(bits, 16);
                    bits.put(count - u32::from(first) - 3, 2);
                }
                Run::Zeros(count) if count <= 10 => {
                    send(bits, 17);
                    bits.put(count - 3, 3);
                }
                Run::Zeros(count) => {
                    send(bits, 18);
                    bits.put(count - 11, 7);
                }
            }
        }
    }

    /// Builds the bit-length tree; the index in `BL_ORDER` of the last length to send.
    fn build_bl_tree(&mut self) -> usize {
        self.scan(true);
        self.scan(false);
        self.builder.build(&mut self.bl);
        let mut max_blindex = BL_CODES - 1;
        while max_blindex >= 3 && self.bl.len[BL_ORDER[max_blindex]] == 0 {
            max_blindex -= 1;
        }
        self.builder.opt_len = self.builder.opt_len.wrapping_add(3 * (max_blindex as u64 + 1) + 5 + 5 + 4);
        max_blindex
    }

    /// zlib's code lengths for symbol frequencies (literal/length symbols with the end of
    /// block counted, and distances): `(lit, dist)` up to each tree's largest code, zlib's
    /// counts of lengths to send.
    #[cfg(feature = "correct")]
    pub(crate) fn zlib_lengths(&mut self, lit_freq: &[u32], dist_freq: &[u32]) -> (Vec<u8>, Vec<u8>) {
        self.lit.freq[..L_CODES].copy_from_slice(&lit_freq[..L_CODES]);
        self.dist.freq[..D_CODES].copy_from_slice(&dist_freq[..D_CODES]);
        self.builder.opt_len = 0;
        self.builder.static_len = 0;
        self.builder.build(&mut self.lit);
        self.builder.build(&mut self.dist);
        let take = |t: &Tree| t.len[..=t.max_code.max(if t.elems == L_CODES { 256 } else { 0 })].iter().map(|&l| l as u8).collect();
        (take(&self.lit), take(&self.dist))
    }

    /// zlib's code-length symbols (with their repeat bits) for the lengths `lit` and `dist`
    /// (sent apart, as zlib sends them).
    #[cfg(feature = "correct")]
    #[allow(clippy::disallowed_methods)] // one tree's code lengths and runs: 316 at most
    pub(crate) fn zlib_runs(lit: &[u8], dist: &[u8]) -> Vec<(u8, u8)> {
        let mut out = Vec::new();
        for lengths in [lit, dist] {
            let len: Vec<u16> = lengths.iter().map(|&l| u16::from(l)).chain([0]).collect();
            for run in runs(&len, lengths.len() - 1) {
                match run {
                    Run::Each(l, count) => out.extend(core::iter::repeat_n((l as u8, 0), count as usize)),
                    Run::Repeat(l, count, first) => {
                        if first {
                            out.push((l as u8, 0));
                        }
                        out.push((16, (count - u32::from(first) - 3) as u8));
                    }
                    Run::Zeros(count) if count <= 10 => out.push((17, (count - 3) as u8)),
                    Run::Zeros(count) => out.push((18, (count - 11) as u8)),
                }
            }
        }
        out
    }

    /// zlib's lengths of the code-length code for code-length symbols `syms`, and how many
    /// of them it sends (4–19, in `BL_ORDER`).
    #[cfg(feature = "correct")]
    pub(crate) fn zlib_cl_lengths(&mut self, syms: &[(u8, u8)]) -> ([u8; 19], usize) {
        self.bl.freq[..BL_CODES].fill(0);
        for &(sym, _) in syms {
            self.bl.freq[usize::from(sym)] += 1;
        }
        self.builder.build(&mut self.bl);
        let mut max_blindex = BL_CODES - 1;
        while max_blindex >= 3 && self.bl.len[BL_ORDER[max_blindex]] == 0 {
            max_blindex -= 1;
        }
        let mut out = [0u8; 19];
        for (o, &l) in out.iter_mut().zip(&self.bl.len) {
            *o = l as u8;
        }
        (out, max_blindex + 1)
    }

    /// Ends the block (`stored` its plain text, if still in the window), as the last one or
    /// not, choosing the smallest of stored, fixed and dynamic coding as zlib does.
    pub(crate) fn flush(&mut self, stored: Option<&[u8]>, stored_len: usize, last: bool) {
        let coding = self.choose(stored.is_some(), stored_len);
        self.emit(coding, stored, last);
    }

    /// The coding zlib chooses for the block (stored only if `stored` may be), with the
    /// trees built for it; its bits but for a stored block's.
    pub(crate) fn choose(&mut self, stored: bool, stored_len: usize) -> Choice {
        let stored_len = stored_len as u64;
        let (mut opt_lenb, static_lenb, max_blindex);
        if self.stored_only {
            opt_lenb = stored_len + 5;
            static_lenb = opt_lenb;
            max_blindex = 0;
        } else {
            self.builder.build(&mut self.lit);
            self.builder.build(&mut self.dist);
            max_blindex = self.build_bl_tree();
            opt_lenb = self.builder.opt_len.wrapping_add(3 + 7) >> 3;
            static_lenb = self.builder.static_len.wrapping_add(3 + 7) >> 3;
            if static_lenb <= opt_lenb || self.fixed_strategy {
                opt_lenb = static_lenb;
            }
        }
        if stored && stored_len + 4 <= opt_lenb {
            Choice::Stored
        } else if static_lenb == opt_lenb {
            Choice::Fixed(3 + self.builder.static_len)
        } else {
            Choice::Dynamic(3 + self.builder.opt_len, max_blindex)
        }
    }

    /// Writes the block as `choice` ([`Blocks::choose`]'s) says (not where its room cannot be
    /// made: [`BitWriter::room`]).
    pub(crate) fn emit(&mut self, choice: Choice, stored: Option<&[u8]>, last: bool) {
        // Room for the whole block, once: its symbols' writes check nothing. A symbol takes 48
        // bits at most, the trees (19 code-length codes, 316 lengths) 563 bytes, the end code,
        // the bits held and the padding 8.
        let most = match (choice, stored) {
            (Choice::Stored, Some(plain)) => plain.len() + 10,
            _ => self.syms.len() * 6 + 600,
        };
        if !self.bits.room(most) {
            return;
        }
        match (choice, stored) {
            (Choice::Stored, Some(plain)) => self.stored_block(plain, last),
            (Choice::Stored | Choice::Fixed(_), _) => {
                self.bits.put(2 + u32::from(last), 3);
                self.compress(true);
            }
            (Choice::Dynamic(_, max_blindex), _) => {
                self.bits.put(4 + u32::from(last), 3);
                #[allow(clippy::cast_possible_truncation)]
                {
                    self.bits.put(self.lit.max_code as u32 + 1 - 257, 5);
                    self.bits.put(self.dist.max_code as u32, 5);
                    self.bits.put(max_blindex as u32 + 1 - 4, 4);
                }
                for &k in &BL_ORDER[..=max_blindex] {
                    self.bits.put(u32::from(self.bl.len[k]), 3);
                }
                self.send_lengths(true);
                self.send_lengths(false);
                self.compress(false);
            }
        }
        self.init_block();
        if last {
            self.bits.align();
        }
    }

    /// A stored block of `plain` (at most 65535 bytes; not where its room cannot be made:
    /// [`BitWriter::room`]).
    #[allow(clippy::disallowed_methods)] // within the room `BitWriter::room` made for the block (C17, C18 item 6)
    pub(crate) fn stored_block(&mut self, plain: &[u8], last: bool) {
        // Header and padding (up to 4 bytes held), sizes, text.
        if !self.bits.room(plain.len() + 10) {
            return;
        }
        self.bits.put(u32::from(last), 3);
        self.bits.align();
        #[allow(clippy::cast_possible_truncation)]
        let len = plain.len() as u16;
        self.bits.out.extend_from_slice(&len.to_le_bytes());
        self.bits.out.extend_from_slice(&(!len).to_le_bytes());
        self.bits.out.extend_from_slice(plain);
    }

    /// Sends the block's symbols and its end with the fixed or its own codes.
    fn compress(&mut self, fixed: bool) {
        let (lcode, llen, dcode, dlen): (&[u16], &[u8], &[u16], &[u8]);
        let (lit_lengths, dist_lengths): (Vec<u8>, Vec<u8>);
        if fixed {
            (lcode, llen, dcode, dlen) = (&STATIC_LCODE, &STATIC_LLEN, &STATIC_DCODE, &STATIC_DLEN);
        } else {
            #[allow(clippy::cast_possible_truncation)]
            {
                lit_lengths = self.lit.len.iter().map(|&l| l as u8).collect();
                dist_lengths = self.dist.len.iter().map(|&l| l as u8).collect();
            }
            (lcode, llen, dcode, dlen) = (&self.lit.code, &lit_lengths, &self.dist.code, &dist_lengths);
        }
        // Every table has a code per symbol (fixed and own ones alike), and the codes below
        // are clamped to theirs (a no-op), so that no lookup needs a check.
        let (Some(lcode), Some(llen), Some(dcode), Some(dlen)) =
            (lcode.first_chunk::<L_CODES>(), llen.first_chunk::<L_CODES>(), dcode.first_chunk::<D_CODES>(), dlen.first_chunk::<D_CODES>())
        else {
            return;
        };
        // A length's code with its extra bits above it (20 bits at most) by the length minus 3,
        // and a distance's likewise (28 at most): one write each instead of two (the bits and
        // their order are the same; a 32 MB tar's blocks were written in 0.85x the time).
        let mut lengths = [(0u32, 0u32); 256];
        for (lc, entry) in lengths.iter_mut().enumerate() {
            let code = usize::from(LENGTH_CODE[lc]).min(28);
            let (s, extra) = (code + END_BLOCK + 1, u32::from(EXTRA_LBITS[code]));
            #[allow(clippy::cast_possible_truncation)]
            let above = lc as u32 - u32::from(BASE_LENGTH[code]);
            *entry = (u32::from(lcode[s]) | above << llen[s], u32::from(llen[s]) + extra);
        }
        let bits = &mut self.bits;
        for &(dist, lc) in &self.syms {
            let lc = usize::from(lc);
            if dist == 0 {
                bits.put(u32::from(lcode[lc]), u32::from(llen[lc]));
                continue;
            }
            let (value, count) = lengths[lc];
            bits.put(value, count);
            let d = usize::from(dist) - 1;
            let code = dist_code(d).min(D_CODES - 1);
            let count = u32::from(dlen[code]);
            #[allow(clippy::cast_possible_truncation)]
            let above = d as u32 - u32::from(BASE_DIST[code]);
            bits.put(u32::from(dcode[code]) | above << count, count + u32::from(EXTRA_DBITS[code]));
        }
        bits.put(u32::from(lcode[END_BLOCK]), u32::from(llen[END_BLOCK]));
    }
}

/// A step of zlib's walk over code lengths (`scan_tree`, `send_tree`).
enum Run {
    /// The length `count` times on its own.
    Each(u16, u32),
    /// A nonzero length repeated `count` times with code 16 (`first`: the length itself sent
    /// first, as the one before differs).
    Repeat(u16, u32, bool),
    /// `count` zeros with code 17 (up to 10) or 18.
    Zeros(u32),
}

/// The walk zlib makes over `len[..=max_code]`.
#[allow(clippy::disallowed_methods)] // one tree's runs: 316 at most
fn runs(len: &[u16], max_code: usize) -> Vec<Run> {
    let at = |n: usize| if n == max_code + 1 { 0xffff } else { len[n] };
    let mut out = Vec::new();
    let mut prev: Option<u16> = None;
    let mut next = at(0);
    let (mut max_count, mut min_count) = if next == 0 { (138, 3) } else { (7, 4) };
    let mut count = 0u32;
    for n in 0..=max_code {
        let cur = next;
        next = at(n + 1);
        count += 1;
        if count < max_count && cur == next {
            continue;
        }
        out.push(if count < min_count {
            Run::Each(cur, count)
        } else if cur != 0 {
            Run::Repeat(cur, count, prev != Some(cur))
        } else {
            Run::Zeros(count)
        });
        count = 0;
        prev = Some(cur);
        (max_count, min_count) = if next == 0 {
            (138, 3)
        } else if cur == next {
            (6, 3)
        } else {
            (7, 4)
        };
    }
    out
}

#[cfg(all(test, target_pointer_width = "32"))]
mod growth_tests {
    use super::*;

    /// One test at a time: each takes a large part of the address space.
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// On a 32-bit target, a stored block written after 1 GiB of stream is kept: doubling the
    /// stream asks for more than a `Vec` holds ("capacity overflow"), so it grows by half (C17;
    /// council round 12, Sol M3, Neon L2; address space only: nothing but the block is written).
    #[test]
    fn stored_blocks_past_1_gib_are_written() {
        let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut b = Blocks::new(2, true, false);
        b.bits.out = alloc::vec![0u8; 1 << 30];
        b.stored_block(&[7; 100], true);
        assert!(!b.bits.full);
        assert_eq!(b.bits.out.len(), (1 << 30) + 105);
        assert_eq!(b.bits.out[1 << 30..][..6], [1, 100, 0, 155, 255, 7]);
        assert_eq!(b.bits.out.capacity(), (1 << 30) + (1 << 29));
    }

    /// The bits a stored block's padding takes after more than 512 MiB of stream: 8 times the
    /// length overflowed a 32-bit `usize` (a panic with overflow checks; council round 12, Sol
    /// L2).
    #[cfg(feature = "correct")]
    #[test]
    fn padding_past_512_mib_is_counted() {
        let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut w = BitWriter { out: alloc::vec![0u8; (1 << 29) + 1], ..BitWriter::default() };
        for (bits, pad) in [(0, 0), (3, 5), (5, 0), (7, 1), (32, 1)] {
            w.put(0, bits);
            assert_eq!((8 - w.bits_in_byte()) % 8, pad, "{bits}");
        }
    }
}
