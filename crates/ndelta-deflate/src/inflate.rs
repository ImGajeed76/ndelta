//! Inflate (RFC 1951), optionally recording what the stream is made of: its blocks, their
//! Huffman code lengths and header, and the literals and copies (tokens) they decode to.
//! Rebuilding a stream exactly needs those, not only the plain text.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use crate::Error;

/// Length bases and extra bits of the length symbols 257–285.
const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
/// Distance bases and extra bits of the distance symbols 0–29.
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13,
];
/// The order in which a dynamic header sends the lengths of the code-length code.
pub(crate) const CL_ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

/// A literal or a copy of earlier output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Token {
    /// One byte.
    Literal(u8),
    /// `len` (3–258) bytes from `dist` (1–32768) back.
    Copy {
        /// Bytes copied.
        len: u16,
        /// How far back they start.
        dist: u16,
    },
}

/// How a block is coded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Coding {
    /// Stored: `padding` holds the bits skipped to the byte boundary after the header (zero
    /// in what encoders write), `len` the bytes.
    Stored {
        /// The skipped bits' value.
        padding: u8,
        /// Bytes stored.
        len: u16,
    },
    /// The fixed codes.
    Fixed,
    /// Codes of its own, described by its header.
    Dynamic(Header),
}

/// A dynamic block's header as sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    /// Literal/length code lengths sent (257–286).
    pub lit_codes: u16,
    /// Distance code lengths sent (1–30).
    pub dist_codes: u8,
    /// Code-length code lengths sent (4–19).
    pub cl_codes: u8,
    /// Lengths of the code-length code, by symbol (0–18).
    pub cl_lengths: [u8; 19],
    /// The code-length symbols sent, each with its repeat bits (16: 2, 17: 3, 18: 7).
    pub cl_symbols: Vec<(u8, u8)>,
    /// The literal/length and distance code lengths they describe.
    pub lengths: Vec<u8>,
}

/// One block of a stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    /// Whether it is marked as the last.
    pub last: bool,
    /// How it is coded.
    pub coding: Coding,
    /// Where its tokens are in [`Stream::tokens`] (stored blocks have none).
    pub tokens: core::ops::Range<usize>,
    /// Where its plain text is in [`Stream::plain`].
    pub plain: core::ops::Range<usize>,
}

/// An inflated stream.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stream {
    /// The plain text.
    pub plain: Vec<u8>,
    /// Bytes of the input the stream took (up to the end of its last block).
    pub consumed: usize,
    /// The bits of the last byte after the stream's end (zero in what encoders write).
    pub tail_bits: u8,
    /// Its blocks (empty unless recorded).
    pub blocks: Vec<Block>,
    /// The tokens of its compressed blocks (empty unless recorded).
    pub tokens: Vec<Token>,
    /// Whether a copy of 258 bytes was written with length code 284 and all its extra bits set
    /// (inflaters take it; zlib, and the rebuilds here, write code 285). Recorded with tokens.
    pub long_258: bool,
}

/// Inflates the raw deflate stream at the start of `data`, producing at most `limit` bytes.
///
/// # Errors
/// [`Error::Truncated`] if the data ends inside the stream, [`Error::Corrupt`] if it is not
/// deflate data, [`Error::Limit`] if the plain text would exceed `limit`.
pub fn inflate(data: &[u8], limit: usize) -> Result<Stream, Error> {
    Inflater::<false, false>::new(data, limit).run().map(|r| r.0)
}

/// As [`inflate`], for a stream whose plain text is said to be `size` bytes (a zip entry's
/// header): room for that much is made at once, not grown by doubling (a 1.7 GB entry moved
/// about 2 GB on its way).
///
/// # Errors
/// As [`inflate`].
pub fn inflate_sized(data: &[u8], limit: usize, size: usize) -> Result<Stream, Error> {
    let mut i = Inflater::<false, false>::new(data, limit);
    i.out.reserve(size.min(limit).saturating_sub(i.out.capacity()));
    i.run().map(|r| r.0)
}

/// As [`inflate`], recording blocks and tokens.
///
/// # Errors
/// As [`inflate`].
pub fn inflate_tokens(data: &[u8], limit: usize) -> Result<Stream, Error> {
    Inflater::<true, false>::new(data, limit).run().map(|r| r.0)
}

/// The tokens of the raw deflate stream at the start of `data` (of at most `limit` bytes of
/// plain text), packed into 32 bits each without the plain text ([`pack`]); a stored block
/// is `STORED | len`.
///
/// # Errors
/// As [`inflate`].
pub fn inflate_packed(data: &[u8], limit: usize) -> Result<Vec<u32>, Error> {
    Inflater::<false, true>::new(data, limit).run().map(|r| r.1)
}

/// A token packed into 32 bits: a literal's byte, or `COPY | len << 16 | dist`.
#[must_use]
pub const fn pack(t: Token) -> u32 {
    match t {
        Token::Literal(b) => b as u32,
        Token::Copy { len, dist } => COPY | (len as u32) << 16 | dist as u32,
    }
}

/// A packed copy's flag ([`pack`]).
pub const COPY: u32 = 1 << 31;
/// A stored block of the low 16 bits' length among packed tokens ([`inflate_packed`]).
pub const STORED: u32 = 1 << 30;

/// Bits of the input, least significant first.
struct Bits<'a> {
    data: &'a [u8],
    /// Next byte to load.
    pos: usize,
    buf: u64,
    /// Valid bits in `buf`.
    n: u32,
    /// Zero bytes loaded past the end.
    over: usize,
}

impl<'a> Bits<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0, buf: 0, n: 0, over: 0 }
    }

    /// 56 to 63 bits in `buf` (zeros past the end of the data).
    #[inline(always)]
    fn refill(&mut self) {
        if let Some(word) = self.data.get(self.pos..).and_then(|rest| rest.first_chunk::<8>()) {
            self.buf |= u64::from_le_bytes(*word) << self.n;
            let k = (63 - self.n) >> 3;
            self.pos += k as usize;
            self.n += k * 8;
        } else {
            self.refill_slow();
        }
    }

    #[inline(never)]
    fn refill_slow(&mut self) {
        while self.n <= 55 {
            if let Some(&b) = self.data.get(self.pos) {
                self.buf |= u64::from(b) << self.n;
                self.pos += 1;
            } else {
                self.over += 1;
            }
            self.n += 8;
        }
    }

    /// The next `count` (at most 32) bits, without taking them; `refill` first.
    #[inline(always)]
    fn peek(&self, count: u32) -> u64 {
        self.buf & ((1u64 << count) - 1)
    }

    #[inline(always)]
    fn skip(&mut self, count: u32) {
        self.buf >>= count;
        self.n -= count;
    }

    /// Takes `count` bits that are in `buf`.
    #[inline(always)]
    fn bits(&mut self, count: u32) -> usize {
        #[allow(clippy::cast_possible_truncation)]
        let v = self.peek(count) as usize;
        self.skip(count);
        v
    }

    /// Takes `count` (at most 32) bits.
    #[inline(always)]
    fn take(&mut self, count: u32) -> u32 {
        if self.n < count {
            self.refill();
        }
        #[allow(clippy::cast_possible_truncation)]
        let v = self.peek(count) as u32;
        self.skip(count);
        v
    }

    /// Bits taken so far.
    const fn used(&self) -> usize {
        (self.pos + self.over) * 8 - self.n as usize
    }

    /// Whether more bits were taken than the data holds.
    const fn overrun(&self) -> bool {
        self.used() > self.data.len() * 8
    }
}

/// Codes of up to this many bits decode with one table lookup.
const FAST_BITS: u32 = 10;

/// A Huffman decoding table: `fast` by the next `FAST_BITS` bits (symbol << 4 | length; length
/// 0 for longer codes), and canonical decoding for those.
struct Table {
    fast: Vec<u16>,
    /// Per length: the first code, the index of its first symbol in `symbols`, the count.
    first: [u32; 16],
    index: [u16; 16],
    count: [u16; 16],
    symbols: Vec<u16>,
    /// Whether any symbol has a code (a distance table may have none).
    empty: bool,
}

impl Table {
    /// The table of `lengths` (0: no code). Over-subscribed lengths are corrupt, and so are
    /// incomplete ones but for a single code of one bit (`allow_single`) or none at all
    /// (`allow_empty`).
    fn new(lengths: &[u8], allow_single: bool, allow_empty: bool) -> Result<Self, Error> {
        let mut count = [0u16; 16];
        for &l in lengths {
            count[usize::from(l)] += 1;
        }
        count[0] = 0;
        let total: u16 = count.iter().sum();
        let mut left: i32 = 1;
        for &c in &count[1..] {
            left = (left << 1) - i32::from(c);
            if left < 0 {
                return Err(Error::Corrupt);
            }
        }
        if left > 0 {
            let single = total == 1 && count[1] == 1;
            if !((single && allow_single) || (total == 0 && allow_empty)) {
                return Err(Error::Corrupt);
            }
        }
        let (mut first, mut index) = ([0u32; 16], [0u16; 16]);
        let (mut code, mut at) = (0u32, 0u16);
        for len in 1..16 {
            code = (code + u32::from(count[len - 1])) << 1;
            first[len] = code;
            index[len] = at;
            at += count[len];
        }
        // `first` above starts at 2 * (code + count[0]) for length 1: count[0] is zero.
        let mut offsets = index;
        let mut symbols = vec![0u16; usize::from(total)];
        for (sym, &l) in lengths.iter().enumerate() {
            if l > 0 {
                let o = &mut offsets[usize::from(l)];
                #[allow(clippy::cast_possible_truncation)]
                {
                    symbols[usize::from(*o)] = sym as u16;
                }
                *o += 1;
            }
        }
        let mut fast = vec![0u16; 1 << FAST_BITS];
        let mut next = first;
        for (sym, &l) in lengths.iter().enumerate() {
            let l = u32::from(l);
            if l == 0 || l > FAST_BITS {
                continue;
            }
            let c = next[l as usize];
            next[l as usize] += 1;
            // Codes go out most significant bit first: the table is indexed by them reversed.
            let rev = c.reverse_bits() >> (32 - l);
            #[allow(clippy::cast_possible_truncation)]
            let entry = (sym as u16) << 4 | l as u16;
            let mut i = rev as usize;
            while i < fast.len() {
                fast[i] = entry;
                i += 1 << l;
            }
        }
        Ok(Self { fast, first, index, count, symbols, empty: total == 0 })
    }

    /// The next symbol; `bits` refilled.
    #[inline(always)]
    fn decode(&self, bits: &mut Bits<'_>) -> Result<usize, Error> {
        #[allow(clippy::cast_possible_truncation)]
        let e = self.fast[bits.peek(FAST_BITS) as usize];
        let l = u32::from(e & 15);
        if l != 0 {
            bits.skip(l);
            return Ok(usize::from(e >> 4));
        }
        self.decode_long(bits)
    }

    #[inline(never)]
    fn decode_long(&self, bits: &mut Bits<'_>) -> Result<usize, Error> {
        if self.empty {
            return Err(Error::Corrupt);
        }
        let mut code = 0u32;
        for len in 1..16 {
            #[allow(clippy::cast_possible_truncation)]
            {
                code = code << 1 | (bits.buf >> (len - 1)) as u32 & 1;
            }
            let k = code.wrapping_sub(self.first[len as usize]);
            if k < u32::from(self.count[len as usize]) {
                bits.skip(len);
                return Ok(usize::from(self.symbols[usize::from(self.index[len as usize]) + k as usize]));
            }
        }
        Err(Error::Corrupt)
    }
}

/// The fixed code tables, built once. Threads that race to build them first each build a
/// copy; one is kept and the others are dropped (no lock, so it works without `std`).
fn fixed_tables() -> &'static (Table, Table) {
    use core::sync::atomic::{AtomicPtr, Ordering};
    static FIXED: AtomicPtr<(Table, Table)> = AtomicPtr::new(core::ptr::null_mut());
    let ptr = FIXED.load(Ordering::Acquire);
    if !ptr.is_null() {
        // SAFETY: a non-null pointer came from `Box::into_raw` below and is never freed.
        #[allow(unsafe_code)]
        return unsafe { &*ptr };
    }
    let mut lit = [8u8; 288];
    lit[144..256].fill(9);
    lit[256..280].fill(7);
    let lit = Table::new(&lit, false, false).unwrap_or_else(|_| unreachable!());
    let dist = Table::new(&[5u8; 32], false, false).unwrap_or_else(|_| unreachable!());
    let built = Box::into_raw(Box::new((lit, dist)));
    let kept = match FIXED.compare_exchange(core::ptr::null_mut(), built, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => built,
        Err(other) => {
            // SAFETY: `built` came from `Box::into_raw` and was never shared.
            #[allow(unsafe_code)]
            drop(unsafe { Box::from_raw(built) });
            other
        }
    };
    // SAFETY: as above, the kept table lives for the rest of the program.
    #[allow(unsafe_code)]
    unsafe {
        &*kept
    }
}

/// With `RECORD`, blocks and tokens are recorded; with `PACKED`, packed tokens only (no plain
/// text).
struct Inflater<'a, const RECORD: bool, const PACKED: bool> {
    bits: Bits<'a>,
    out: Vec<u8>,
    /// The plain text's length (`PACKED`).
    len: usize,
    limit: usize,
    blocks: Vec<Block>,
    tokens: Vec<Token>,
    packed: Vec<u32>,
    long_258: bool,
}

impl<'a, const RECORD: bool, const PACKED: bool> Inflater<'a, RECORD, PACKED> {
    fn new(data: &'a [u8], limit: usize) -> Self {
        let guess = data.len().saturating_mul(3).min(limit).min(1 << 26);
        Self {
            bits: Bits::new(data),
            out: Vec::with_capacity(if PACKED { 0 } else { guess }),
            len: 0,
            limit,
            blocks: Vec::new(),
            tokens: Vec::new(),
            packed: Vec::with_capacity(if PACKED { guess / 4 } else { 0 }),
            long_258: false,
        }
    }

    /// The plain text's length so far.
    #[inline(always)]
    fn plain_len(&self) -> usize {
        if PACKED { self.len } else { self.out.len() }
    }

    fn run(mut self) -> Result<(Stream, Vec<u32>), Error> {
        loop {
            self.bits.refill();
            let last = self.bits.take(1) == 1;
            let kind = self.bits.take(2);
            let (start, first_token) = (self.plain_len(), self.tokens.len());
            let coding = match kind {
                0 => self.stored()?,
                1 => {
                    let (lit, dist) = fixed_tables();
                    self.codes(lit, dist)?;
                    Coding::Fixed
                }
                2 => {
                    let (header, lit, dist) = self.header()?;
                    self.codes(&lit, &dist)?;
                    Coding::Dynamic(header)
                }
                _ => return Err(Error::Corrupt),
            };
            if self.bits.overrun() {
                return Err(Error::Truncated);
            }
            if RECORD {
                self.blocks.push(Block {
                    last,
                    coding,
                    tokens: first_token..self.tokens.len(),
                    plain: start..self.plain_len(),
                });
            }
            if last {
                break;
            }
        }
        let used = self.bits.used();
        let tail = (8 - used % 8) % 8;
        #[allow(clippy::cast_possible_truncation)]
        let tail_bits = if tail == 0 { 0 } else { self.bits.take(tail as u32) as u8 };
        Ok((
            Stream {
                plain: self.out,
                consumed: used.div_ceil(8),
                tail_bits,
                blocks: self.blocks,
                tokens: self.tokens,
                long_258: self.long_258,
            },
            self.packed,
        ))
    }

    fn stored(&mut self) -> Result<Coding, Error> {
        let pad = (8 - self.bits.used() % 8) % 8;
        #[allow(clippy::cast_possible_truncation)]
        let padding = self.bits.take(pad as u32) as u8;
        let len = self.bits.take(16);
        let nlen = self.bits.take(16);
        if self.bits.overrun() {
            return Err(Error::Truncated);
        }
        if len != !nlen & 0xffff {
            return Err(Error::Corrupt);
        }
        let len = len as usize;
        if len > self.limit - self.plain_len() {
            return Err(Error::Limit);
        }
        // The bytes left in the bit buffer come first, then the data itself.
        let at = self.bits.used() / 8;
        let bytes = self.bits.data.get(at..at + len).ok_or(Error::Truncated)?;
        if PACKED {
            #[allow(clippy::cast_possible_truncation)]
            self.packed.push(STORED | len as u32);
            self.len += len;
        } else {
            self.out.extend_from_slice(bytes);
        }
        self.bits = Bits { data: self.bits.data, pos: at + len, buf: 0, n: 0, over: 0 };
        #[allow(clippy::cast_possible_truncation)]
        Ok(Coding::Stored { padding, len: len as u16 })
    }

    fn header(&mut self) -> Result<(Header, Table, Table), Error> {
        self.bits.refill();
        let lit_codes = self.bits.take(5) as usize + 257;
        let dist_codes = self.bits.take(5) as usize + 1;
        let cl_codes = self.bits.take(4) as usize + 4;
        if lit_codes > 286 || dist_codes > 30 {
            return Err(Error::Corrupt);
        }
        let mut cl_lengths = [0u8; 19];
        self.bits.refill();
        for &k in &CL_ORDER[..cl_codes] {
            #[allow(clippy::cast_possible_truncation)]
            {
                cl_lengths[k] = self.bits.take(3) as u8;
            }
        }
        let cl = Table::new(&cl_lengths, false, false)?;
        let mut lengths = Vec::with_capacity(lit_codes + dist_codes);
        let mut cl_symbols = Vec::new();
        while lengths.len() < lit_codes + dist_codes {
            self.bits.refill();
            let sym = cl.decode(&mut self.bits)?;
            let (value, count, extra) = match sym {
                0..=15 => (sym, 1, 0),
                16 => {
                    let prev = *lengths.last().ok_or(Error::Corrupt)?;
                    let e = self.bits.take(2);
                    (usize::from(prev), 3 + e as usize, e)
                }
                17 => {
                    let e = self.bits.take(3);
                    (0, 3 + e as usize, e)
                }
                _ => {
                    let e = self.bits.take(7);
                    (0, 11 + e as usize, e)
                }
            };
            if lengths.len() + count > lit_codes + dist_codes {
                return Err(Error::Corrupt);
            }
            if RECORD {
                #[allow(clippy::cast_possible_truncation)]
                cl_symbols.push((sym as u8, extra as u8));
            }
            #[allow(clippy::cast_possible_truncation)]
            lengths.resize(lengths.len() + count, value as u8);
        }
        if lengths[256] == 0 {
            return Err(Error::Corrupt);
        }
        let lit = Table::new(&lengths[..lit_codes], true, false)?;
        let dist = Table::new(&lengths[lit_codes..], true, true)?;
        #[allow(clippy::cast_possible_truncation)]
        let header = Header {
            lit_codes: lit_codes as u16,
            dist_codes: dist_codes as u8,
            cl_codes: cl_codes as u8,
            cl_lengths,
            cl_symbols,
            lengths: if RECORD { lengths } else { Vec::new() },
        };
        Ok((header, lit, dist))
    }

    /// Decodes a compressed block's symbols up to its end.
    fn codes(&mut self, lit: &Table, dist: &Table) -> Result<(), Error> {
        loop {
            // A symbol takes at most 15 bits; a length's extra bits, the distance and its
            // extra bits at most 5 + 15 + 13 more.
            if self.bits.n < 15 {
                self.bits.refill();
            }
            let sym = lit.decode(&mut self.bits)?;
            if sym < 256 {
                if self.plain_len() == self.limit {
                    return Err(Error::Limit);
                }
                #[allow(clippy::cast_possible_truncation)]
                let byte = sym as u8;
                if PACKED {
                    self.packed.push(u32::from(byte));
                    self.len += 1;
                    continue;
                }
                self.out.push(byte);
                if RECORD {
                    self.tokens.push(Token::Literal(byte));
                }
                continue;
            }
            if sym == 256 {
                return Ok(());
            }
            if self.bits.n < 33 {
                self.bits.refill();
            }
            let k = sym - 257;
            let (&base, &extra) = LEN_BASE.get(k).zip(LEN_EXTRA.get(k)).ok_or(Error::Corrupt)?;
            let len = usize::from(base) + self.bits.bits(u32::from(extra));
            if RECORD && len == 258 && k == 27 {
                self.long_258 = true;
            }
            let d = dist.decode(&mut self.bits)?;
            let (&base, &extra) = DIST_BASE.get(d).zip(DIST_EXTRA.get(d)).ok_or(Error::Corrupt)?;
            let d = usize::from(base) + self.bits.bits(u32::from(extra));
            if d > self.plain_len() {
                return Err(Error::Corrupt);
            }
            if len > self.limit - self.plain_len() {
                return Err(Error::Limit);
            }
            if PACKED {
                #[allow(clippy::cast_possible_truncation)]
                self.packed.push(COPY | (len as u32) << 16 | d as u32);
                self.len += len;
                continue;
            }
            if RECORD {
                #[allow(clippy::cast_possible_truncation)]
                self.tokens.push(Token::Copy { len: len as u16, dist: d as u16 });
            }
            copy_back(&mut self.out, d, len);
        }
    }
}

/// Appends `len` bytes from `dist` back (at most `out.len()`), repeating when they overlap.
#[inline(always)]
fn copy_back(out: &mut Vec<u8>, dist: usize, len: usize) {
    let start = out.len() - dist;
    if len <= 16 && dist >= 16 {
        // One fixed-size move, the excess dropped.
        let at = out.len();
        out.extend_from_within(start..start + 16);
        out.truncate(at + len);
        return;
    }
    if dist >= len {
        out.extend_from_within(start..start + len);
        return;
    }
    let end = out.len() + len;
    while out.len() < end {
        let piece = (out.len() - start).min(end - out.len());
        out.extend_from_within(start..start + piece);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_fixed_and_dynamic() {
        // Stored block "abc", last.
        let stored = [0x01, 3, 0, 0xfc, 0xff, b'a', b'b', b'c'];
        let s = inflate_tokens(&stored, 100).expect("stored");
        assert_eq!(s.plain, b"abc");
        assert_eq!(s.consumed, stored.len());
        // Fixed codes: zlib's output for "a" at level 1 ("4b 04 00").
        let fixed = [0x4b, 0x04, 0x00];
        let s = inflate_tokens(&fixed, 100).expect("fixed");
        assert_eq!(s.plain, b"a");
        assert_eq!(s.tokens, [Token::Literal(b'a')]);
        assert!(matches!(s.blocks[0].coding, Coding::Fixed));
    }

    #[test]
    fn errors() {
        assert_eq!(inflate(&[], 10), Err(Error::Truncated));
        assert_eq!(inflate(&[0x07], 10), Err(Error::Corrupt));
        assert_eq!(inflate(&[0x01, 3, 0, 0xfc, 0xff, b'a', b'b', b'c'], 2), Err(Error::Limit));
        assert_eq!(inflate(&[0x01, 3, 0, 0xfc, 0xff, b'a'], 10), Err(Error::Truncated));
    }
}
