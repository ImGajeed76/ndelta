//! Inflate (RFC 1951), optionally recording what the stream is made of: its blocks, their
//! Huffman code lengths and header, and the literals and copies (tokens) they decode to.
//! Rebuilding a stream exactly needs those, not only the plain text.

use alloc::borrow::Cow;
use alloc::boxed::Box;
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
pub struct Stream<'p> {
    /// The plain text (borrowed where it was given: [`inflate_tokens_of`]).
    pub plain: Cow<'p, [u8]>,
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
/// deflate data, [`Error::Limit`] if the plain text would exceed `limit` or the memory for it
/// cannot be allocated.
pub fn inflate(data: &[u8], limit: usize) -> Result<Stream<'static>, Error> {
    Inflater::<false, false>::new(data, limit, None).run().map(|r| r.0)
}

/// As [`inflate`], for a stream whose plain text is said to be `size` bytes (a zip entry's
/// header): room for that much is made at once, not grown by doubling (a 1.7 GB entry moved
/// about 2 GB on its way). The size is a hint only: room for more than the data can inflate to
/// is never made, and the plain text may be longer or shorter.
///
/// # Errors
/// As [`inflate`].
pub fn inflate_sized(data: &[u8], limit: usize, size: usize) -> Result<Stream<'static>, Error> {
    Inflater::<false, false>::new(data, limit, Some(size)).run().map(|r| r.0)
}

/// Not part of the public API: for `ndelta`'s scan. As [`inflate_sized`] (`size`; `None`: as
/// [`inflate`]), adding to `walked` the input bytes read and the plain bytes made, where it
/// fails too (what a candidate that is no stream cost), and setting `oom` where growing the
/// output failed rather than reaching `limit`.
///
/// # Errors
/// As [`inflate`].
#[doc(hidden)]
pub fn inflate_walked(data: &[u8], limit: usize, size: Option<usize>, (oom, walked): (&mut bool, &mut usize)) -> Result<Stream<'static>, Error> {
    let mut inflater = Inflater::<false, false>::new(data, limit, size);
    let blocks = inflater.blocks();
    *walked = walked.saturating_add(inflater.bits.pos).saturating_add(inflater.len);
    // Invariant: `Inflater::<false, false>::new` sizes `out` to at least `SLACK`, `codes` always
    // restores `out`, and only `grow` takes `out` before returning on `make_room` failure.
    if blocks.is_err() && inflater.out.is_empty() {
        *oom = true;
    }
    blocks?;
    inflater.finish().map(|r| r.0)
}

/// As [`inflate`], recording blocks and tokens.
///
/// # Errors
/// As [`inflate`]; [`Error::Limit`] also where the records cannot be held.
pub fn inflate_tokens(data: &[u8], limit: usize) -> Result<Stream<'static>, Error> {
    Inflater::<true, false>::new(data, limit, None).run().map(|r| r.0)
}

/// As [`inflate_tokens`], for a stream known to inflate to `plain`: its blocks and tokens, with
/// `plain` as its text, each symbol checked against it as it is decoded and none written again
/// (a second copy of the text was as large as the text: 165 MB of a tar stream's analysis).
///
/// # Errors
/// As [`inflate_tokens`]; [`Error::Corrupt`] where the stream does not make exactly `plain`.
pub fn inflate_tokens_of<'p>(data: &[u8], plain: &'p [u8]) -> Result<Stream<'p>, Error> {
    let mut inflater = Inflater::<true, true>::new(data, plain.len(), Some(plain.len()));
    inflater.against = plain;
    let (s, _) = inflater.run()?;
    Ok(Stream { plain: Cow::Borrowed(plain), consumed: s.consumed, tail_bits: s.tail_bits, blocks: s.blocks, tokens: s.tokens, long_258: s.long_258 })
}

/// The tokens of the raw deflate stream at the start of `data` (of at most `limit` bytes of
/// plain text), packed into 32 bits each without the plain text ([`pack`]); a stored block
/// is `STORED | len`.
///
/// # Errors
/// As [`inflate`]; [`Error::Limit`] also where the tokens cannot be held.
pub fn inflate_packed(data: &[u8], limit: usize) -> Result<Vec<u32>, Error> {
    Inflater::<false, true>::new(data, limit, None).run().map(|r| r.1)
}

/// Whether `stream` is made as an inflate makes one ([`inflate_tokens`]), as far as the code
/// that takes a caller's stream relies on it: the blocks take the tokens in order, each once (a
/// stored block none, where it is); each block's text is where it makes it, and the blocks make
/// the plain text, no more and no less (counted in 64 bits: stored blocks could sum past a 32-bit
/// position); copies of 3 to 258 bytes from 1 to 32,768 back; a dynamic block's header of 257 to
/// 286 literal/length codes, 1 to 30 distance codes and 4 to 19 code-length codes, its lengths as
/// many as those codes. A caller's stream (every field is public) that is not is refused rather
/// than indexed past (the corrections, [`find_recipe`](crate::zlib::find_recipe)).
pub(crate) fn well_formed(stream: &Stream) -> bool {
    // The next token a block takes, and the bytes the blocks make.
    let (mut next, mut made) = (0usize, 0u64);
    let blocks = stream.blocks.iter().all(|b| {
        let from = made;
        let header = match &b.coding {
            Coding::Stored { len, .. } => {
                made += u64::from(*len);
                b.tokens.is_empty()
            }
            Coding::Fixed => true,
            Coding::Dynamic(h) => {
                (257..=286).contains(&h.lit_codes)
                    && (1..=30).contains(&h.dist_codes)
                    && (4..=19).contains(&h.cl_codes)
                    && h.lengths.len() == usize::from(h.lit_codes) + usize::from(h.dist_codes)
            }
        };
        let in_order = b.tokens.start == next;
        next = b.tokens.end;
        let copy = |t: &Token| match *t {
            Token::Literal(_) => {
                made += 1;
                true
            }
            Token::Copy { len, dist } => {
                made += u64::from(len);
                (3..=258).contains(&len) && (1..=32_768).contains(&dist)
            }
        };
        header
            && in_order
            && stream.tokens.get(b.tokens.clone()).is_some_and(|tokens| tokens.iter().all(copy))
            && b.plain.start as u64 == from
            && b.plain.end as u64 == made
    });
    blocks && next == stream.tokens.len() && made == stream.plain.len() as u64
}

/// Whether `stream`'s blocks take its tokens in order, each once (a stored block none, where it
/// is): the part of [`well_formed`] that a walk of the blocks' tokens relies on, in a step a block
/// ([`follow_tokens`](crate::zlib::follow_tokens)' check, whose results are compared with the
/// stream's bytes in the end: a pass over the tokens took 0.4% of an APK's encode).
pub(crate) fn tokens_in_order(stream: &Stream) -> bool {
    let mut next = 0;
    let in_order = stream.blocks.iter().all(|b| {
        let stored = matches!(b.coding, Coding::Stored { .. });
        let taken = b.tokens.start == next && b.tokens.start <= b.tokens.end && !(stored && b.tokens.end > next);
        next = b.tokens.end;
        taken
    });
    in_order && next == stream.tokens.len()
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

/// The plain bytes of a packed token or stored block.
pub(crate) const fn packed_len(v: u32) -> usize {
    if v & COPY != 0 {
        ((v >> 16) & 0x1ff) as usize
    } else if v & STORED != 0 {
        (v & 0xffff) as usize
    } else {
        1
    }
}

/// Bits of the input, least significant first.
#[derive(Clone, Copy)]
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
            *self = self.refill_slow();
        }
    }

    /// As `refill`; `AHEAD`: 8 bytes are left (no slow path, nothing called).
    #[inline(always)]
    fn refill_if<const AHEAD: bool>(&mut self) {
        if AHEAD {
            let word: [u8; 8] = self.data[self.pos..self.pos + 8].try_into().unwrap_or_default();
            self.buf |= u64::from_le_bytes(word) << self.n;
            let k = (63 - self.n) >> 3;
            self.pos += k as usize;
            self.n += k * 8;
        } else {
            self.refill();
        }
    }

    /// Near the end of the data. By value: a decoding loop keeps its bits in registers.
    #[inline(never)]
    fn refill_slow(mut self) -> Self {
        while self.n <= 55 {
            if let Some(&b) = self.data.get(self.pos) {
                self.buf |= u64::from(b) << self.n;
                self.pos += 1;
            } else {
                self.over += 1;
            }
            self.n += 8;
        }
        self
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

    /// Bits taken so far: in 64 bits (8 times a `usize` of bytes passed 32 bits past 512 MiB
    /// on 32-bit targets, council round 13).
    const fn used(&self) -> u64 {
        (self.pos as u64 + self.over as u64) * 8 - self.n as u64
    }

    /// Whether more bits were taken than the data holds.
    const fn overrun(&self) -> bool {
        self.used() > self.data.len() as u64 * 8
    }
}

/// Plain bytes a byte of deflate data gives at most: four 258-byte copies of two bits each.
const MAX_RATIO: usize = 4 * 258;

/// Room made at first for plain text of unknown size.
const FIRST_ROOM: usize = 1 << 20;

/// Codes of up to this many bits decode with one table lookup.
const FAST_BITS: u32 = 10;

/// Bytes the output keeps writable past the text: a copy is written in whole words, up to 15
/// bytes past its end.
const SLACK: usize = 258 + 16;

// A table entry: the code's length in the low 6 bits (0 for codes longer than `FAST_BITS`),
// the extra bits that follow it at bits 8-11, the kind, and the value from bit 16 on: the
// literal's byte, the length's or distance's base, or the symbol (code-length codes).
const LITERAL: u32 = 1 << 12;
const END: u32 = 1 << 13;
/// Length symbols 286-287 and distance symbols 30-31: corrupt.
const INVALID: u32 = 1 << 14;

/// Entries of the literal/length symbols, their lengths left out.
#[allow(clippy::cast_lossless, clippy::cast_possible_truncation)]
static LITLEN: [u32; 288] = {
    let mut e = [INVALID; 288];
    let mut s = 0;
    while s < 286 {
        e[s] = if s < 256 {
            (s as u32) << 16 | LITERAL
        } else if s == 256 {
            END
        } else {
            (LEN_BASE[s - 257] as u32) << 16 | (LEN_EXTRA[s - 257] as u32) << 8
        };
        s += 1;
    }
    e
};

/// Entries of the distance symbols.
#[allow(clippy::cast_lossless)]
static DISTANCES: [u32; 32] = {
    let mut e = [INVALID; 32];
    let mut s = 0;
    while s < 30 {
        e[s] = (DIST_BASE[s] as u32) << 16 | (DIST_EXTRA[s] as u32) << 8;
        s += 1;
    }
    e
};

/// Entries of the code-length symbols.
#[allow(clippy::cast_possible_truncation)]
static CODE_LENGTHS: [u32; 19] = {
    let mut e = [0; 19];
    let mut s = 0;
    while s < 19 {
        e[s] = (s as u32) << 16;
        s += 1;
    }
    e
};

/// A Huffman decoding table: entries by the next `FAST_BITS` bits, and canonical decoding for
/// longer codes.
struct Table {
    fast: [u32; 1 << FAST_BITS],
    /// Per length: the first code, the index of its first symbol in `symbols`, the count.
    first: [u32; 16],
    index: [u16; 16],
    count: [u16; 16],
    /// The symbols in canonical order.
    symbols: [u16; 288],
    /// Entries by symbol.
    entries: &'static [u32],
    /// Whether any symbol has a code (a distance table may have none).
    empty: bool,
}

impl Table {
    const fn new(entries: &'static [u32]) -> Self {
        Self {
            fast: [0; 1 << FAST_BITS],
            first: [0; 16],
            index: [0; 16],
            count: [0; 16],
            symbols: [0; 288],
            entries,
            empty: true,
        }
    }

    /// Builds the table of `lengths` (0: no code; at most as many as `entries`).
    /// Over-subscribed lengths are corrupt, and so are incomplete ones but for a single code of
    /// one bit (`allow_single`) or none at all (`allow_empty`).
    fn build(&mut self, lengths: &[u8], allow_single: bool, allow_empty: bool) -> Result<(), Error> {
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
        for (sym, &l) in lengths.iter().enumerate() {
            if l > 0 {
                let o = &mut offsets[usize::from(l)];
                #[allow(clippy::cast_possible_truncation)]
                {
                    self.symbols[usize::from(*o)] = sym as u16;
                }
                *o += 1;
            }
        }
        // Codes go out most significant bit first, so the table is indexed by them reversed.
        // Each code is written once, in canonical order, into a table as wide as the code; the
        // table is doubled whenever the codes get longer (libdeflate's way).
        let fast = &mut self.fast;
        fast[..2].fill(0);
        let mut width = 2;
        // The next code, bit-reversed.
        let mut rev = 0usize;
        'fill: for len in 1..=FAST_BITS {
            let n = usize::from(count[len as usize]);
            if n == 0 {
                continue;
            }
            while width < 1 << len {
                fast.copy_within(..width, width);
                width *= 2;
            }
            let at = usize::from(index[len as usize]);
            for &sym in &self.symbols[at..at + n] {
                fast[rev] = self.entries[usize::from(sym)] | len;
                let zeros = rev ^ ((1 << len) - 1);
                if zeros == 0 {
                    // The code is complete.
                    break 'fill;
                }
                let bit = 1 << zeros.ilog2();
                rev = rev & (bit - 1) | bit;
            }
        }
        while width < fast.len() {
            fast.copy_within(..width, width);
            width *= 2;
        }
        (self.first, self.index, self.count, self.empty) = (first, index, count, total == 0);
        Ok(())
    }

    /// The next code's entry (its length in the low bits), the code taken; `bits` refilled.
    /// `INLINE`: longer codes too are decoded here (nothing called).
    #[inline(always)]
    fn entry<const INLINE: bool>(&self, bits: &mut Bits<'_>) -> Result<u32, Error> {
        #[allow(clippy::cast_possible_truncation)]
        let e = self.fast[bits.peek(FAST_BITS) as usize];
        if e & 63 != 0 {
            bits.skip(e & 63);
            return Ok(e);
        }
        let (e, len) = if INLINE { self.decode_long_here(bits.buf) } else { self.decode_long(bits.buf) }?;
        bits.skip(len);
        Ok(e)
    }

    /// The next symbol; `bits` refilled.
    #[inline(always)]
    fn decode(&self, bits: &mut Bits<'_>) -> Result<usize, Error> {
        self.entry::<false>(bits).map(|e| (e >> 16) as usize)
    }

    #[inline(never)]
    fn decode_long(&self, buf: u64) -> Result<(u32, u32), Error> {
        self.decode_long_here(buf)
    }

    /// The entry and length of the code longer than `FAST_BITS` that `buf` starts with:
    /// canonical decoding from `FAST_BITS + 1` bits on (no shorter code starts with these bits,
    /// or their entry would be there).
    #[inline(always)]
    fn decode_long_here(&self, buf: u64) -> Result<(u32, u32), Error> {
        if self.empty {
            return Err(Error::Corrupt);
        }
        #[allow(clippy::cast_possible_truncation)]
        let mut code = (buf as u32 & ((1 << FAST_BITS) - 1)).reverse_bits() >> (32 - FAST_BITS);
        for len in FAST_BITS + 1..16 {
            #[allow(clippy::cast_possible_truncation)]
            {
                code = code << 1 | (buf >> (len - 1)) as u32 & 1;
            }
            let k = code.wrapping_sub(self.first[len as usize]);
            if k < u32::from(self.count[len as usize]) {
                let sym = self.symbols[usize::from(self.index[len as usize]) + k as usize];
                return Ok((self.entries[usize::from(sym)], len));
            }
        }
        Err(Error::Corrupt)
    }
}

/// The tables of dynamic blocks, built again for each.
struct Tables {
    cl: Table,
    lit: Table,
    dist: Table,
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
    let mut lengths = [8u8; 288];
    lengths[144..256].fill(9);
    lengths[256..280].fill(7);
    let mut tables = Box::new((Table::new(&LITLEN), Table::new(&DISTANCES)));
    tables.0.build(&lengths, false, false).unwrap_or_else(|_| unreachable!());
    tables.1.build(&[5u8; 32], false, false).unwrap_or_else(|_| unreachable!());
    let built = Box::into_raw(tables);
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
    /// The plain text, then zeros: at least `SLACK` bytes past it (unless `PACKED`).
    out: Vec<u8>,
    /// The plain text's length.
    len: usize,
    limit: usize,
    blocks: Vec<Block>,
    tokens: Vec<Token>,
    packed: Vec<u32>,
    long_258: bool,
    /// With `RECORD` and `PACKED`: the text the stream must make, checked instead of written
    /// ([`inflate_tokens_of`]).
    against: &'a [u8],
}

impl<'a, const RECORD: bool, const PACKED: bool> Inflater<'a, RECORD, PACKED> {
    /// Room is made for `size` bytes of plain text, or a guess: never for more than `FIRST_ROOM`
    /// upfront (declared sizes may come from untrusted headers, and `data` may run on far past
    /// the stream: a zip entry's is the rest of the archive), nor more than the data can inflate
    /// to. More is made by doubling as bytes are decoded. Packed tokens are only taken from whole
    /// streams: room for those as before.
    #[allow(clippy::disallowed_methods)] // the first room: 1 MiB at most (`FIRST_ROOM`), and packed symbols 2^24 at most; then grown through `grow` and `put`
    fn new(data: &'a [u8], limit: usize, size: Option<usize>) -> Self {
        let most = data.len().saturating_mul(MAX_RATIO);
        let guess = size.unwrap_or_else(|| data.len().saturating_mul(3)).min(FIRST_ROOM).min(most).min(limit);
        let mut out = Vec::new();
        if !PACKED {
            out.reserve_exact(guess.saturating_add(SLACK));
            // As `grow(out, SLACK, limit)` makes it, within the room just made (at least `SLACK`).
            out.resize((1 << 12).min(out.capacity()).min(limit.saturating_add(SLACK)).max(SLACK), 0);
        }
        Self {
            bits: Bits::new(data),
            out,
            len: 0,
            limit,
            blocks: Vec::new(),
            tokens: Vec::new(),
            packed: Vec::with_capacity(if PACKED && !RECORD { data.len().saturating_mul(3).min(1 << 26).min(limit) / 4 } else { 0 }),
            long_258: false,
            against: &[],
        }
    }

    fn run(mut self) -> Result<(Stream<'static>, Vec<u32>), Error> {
        self.blocks()?;
        self.finish()
    }

    /// The blocks, decoded (out of line: shared by [`inflate_walked`] and the inflate of the same
    /// kind, not written twice).
    #[inline(never)]
    fn blocks(&mut self) -> Result<(), Error> {
        let mut tables: Option<Box<Tables>> = None;
        loop {
            self.bits.refill();
            let last = self.bits.take(1) == 1;
            let kind = self.bits.take(2);
            let (start, first_token) = (self.len, self.tokens.len());
            let coding = match kind {
                0 => self.stored()?,
                1 => {
                    let (lit, dist) = fixed_tables();
                    self.codes(lit, dist)?;
                    Coding::Fixed
                }
                2 => {
                    let t = tables.get_or_insert_with(|| {
                        Box::new(Tables { cl: Table::new(&CODE_LENGTHS), lit: Table::new(&LITLEN), dist: Table::new(&DISTANCES) })
                    });
                    let header = self.header(t)?;
                    self.codes(&t.lit, &t.dist)?;
                    Coding::Dynamic(header)
                }
                _ => return Err(Error::Corrupt),
            };
            if self.bits.overrun() {
                return Err(Error::Truncated);
            }
            if RECORD {
                put(&mut self.blocks, Block { last, coding, tokens: first_token..self.tokens.len(), plain: start..self.len })?;
            }
            if last {
                return Ok(());
            }
        }
    }

    /// The stream of the blocks decoded.
    fn finish(mut self) -> Result<(Stream<'static>, Vec<u32>), Error> {
        let used = self.bits.used();
        let tail = (8 - used % 8) % 8;
        #[allow(clippy::cast_possible_truncation)]
        let tail_bits = if tail == 0 { 0 } else { self.bits.take(tail as u32) as u8 };
        // Within the data (not overrun): its bytes fit a `usize`.
        #[allow(clippy::cast_possible_truncation)]
        let consumed = used.div_ceil(8) as usize;
        if RECORD && PACKED && self.len != self.against.len() {
            return Err(Error::Corrupt);
        }
        self.out.truncate(self.len);
        Ok((
            Stream {
                plain: Cow::Owned(self.out),
                consumed,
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
        if len > self.limit - self.len {
            return Err(Error::Limit);
        }
        // The bytes left in the bit buffer come first, then the data itself (within the data:
        // not overrun).
        #[allow(clippy::cast_possible_truncation)]
        let at = (self.bits.used() / 8) as usize;
        let bytes = self.bits.data.get(at..at + len).ok_or(Error::Truncated)?;
        if PACKED && RECORD {
            if self.against.get(self.len..self.len + len) != Some(bytes) {
                return Err(Error::Corrupt);
            }
        } else if PACKED {
            #[allow(clippy::cast_possible_truncation)]
            put(&mut self.packed, STORED | len as u32)?;
        } else {
            if self.len + len + SLACK > self.out.len() {
                self.out = grow(core::mem::take(&mut self.out), self.len + len + SLACK, self.limit)?;
            }
            self.out[self.len..self.len + len].copy_from_slice(bytes);
        }
        self.len += len;
        self.bits = Bits { data: self.bits.data, pos: at + len, buf: 0, n: 0, over: 0 };
        #[allow(clippy::cast_possible_truncation)]
        Ok(Coding::Stored { padding, len: len as u16 })
    }

    #[allow(clippy::disallowed_methods)] // one code-length symbol a tree's entry: 316 at most (recorded streams)
    fn header(&mut self, t: &mut Tables) -> Result<Header, Error> {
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
        t.cl.build(&cl_lengths, false, false)?;
        let total = lit_codes + dist_codes;
        let mut lengths = [0u8; 286 + 30];
        let mut have = 0;
        let mut cl_symbols = Vec::new();
        while have < total {
            self.bits.refill();
            let sym = t.cl.decode(&mut self.bits)?;
            let (value, count, extra) = match sym {
                0..=15 => (sym, 1, 0),
                16 => {
                    let prev = *lengths[..have].last().ok_or(Error::Corrupt)?;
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
            if have + count > total {
                return Err(Error::Corrupt);
            }
            if RECORD {
                #[allow(clippy::cast_possible_truncation)]
                cl_symbols.push((sym as u8, extra as u8));
            }
            #[allow(clippy::cast_possible_truncation)]
            lengths[have..have + count].fill(value as u8);
            have += count;
        }
        if lengths[256] == 0 {
            return Err(Error::Corrupt);
        }
        t.lit.build(&lengths[..lit_codes], true, false)?;
        t.dist.build(&lengths[lit_codes..total], true, true)?;
        #[allow(clippy::cast_possible_truncation)]
        Ok(Header {
            lit_codes: lit_codes as u16,
            dist_codes: dist_codes as u8,
            cl_codes: cl_codes as u8,
            cl_lengths,
            cl_symbols,
            lengths: if RECORD { lengths[..total].to_vec() } else { Vec::new() },
        })
    }

    /// Decodes a compressed block's symbols up to its end.
    fn codes(&mut self, lit: &Table, dist: &Table) -> Result<(), Error> {
        // Bits, output and position in locals, which stay in registers: the fast loop calls
        // nothing, and the slow paths take and give them by value.
        let mut bits = self.bits;
        let mut out = core::mem::take(&mut self.out);
        let mut pos = self.len;
        // Before this the input has 16 bytes left, for the two refills a symbol may need.
        let input_end = bits.data.len().saturating_sub(16);
        let res = 'outer: loop {
            // Below this any symbol has room and is within the limit.
            let fast_end = if PACKED { self.limit } else { out.len() - SLACK }.min(self.limit.saturating_sub(258));
            // Inflaters that record take one symbol at a time (a fast loop for each would add
            // its code twice more); `!RECORD && !PACKED` (`inflate_walked`) also writes back on
            // error so failed blocks count their work.
            if !RECORD && !PACKED {
                while pos < fast_end && bits.pos <= input_end {
                    match self.symbol::<true>(lit, dist, &mut bits, &mut out, &mut pos) {
                        Ok(false) => {}
                        r => break 'outer r,
                    }
                }
                match self.symbol::<false>(lit, dist, &mut bits, &mut out, &mut pos) {
                    Ok(false) => {}
                    r => break 'outer r,
                }
            } else if self.symbol::<false>(lit, dist, &mut bits, &mut out, &mut pos)? {
                break Ok(true);
            }
        };
        (self.bits, self.out, self.len) = (bits, out, pos);
        res.map(|_| ())
    }

    /// Decodes a symbol into `out` at `pos`: whether it ends the block. `SAFE`: the input has
    /// 16 bytes left, and `out` room for any symbol within the limit.
    #[inline(always)]
    fn symbol<const SAFE: bool>(&mut self, lit: &Table, dist: &Table, bits: &mut Bits<'a>, out: &mut Vec<u8>, pos: &mut usize) -> Result<bool, Error> {
        // Past the end of the data the bits read as zeros: a stream cut short inside a block
        // whose all-zero code is a copy went on copying until the limit (20 bytes of a container
        // scan's candidate made 256 MiB in 4.8 s) before its end was found truncated.
        if !SAFE && bits.over > 0 && bits.overrun() {
            return Err(Error::Truncated);
        }
        // A symbol takes at most 15 bits; a length's extra bits, the distance and its extra
        // bits at most 5 + 15 + 13 more.
        if bits.n < 15 {
            bits.refill_if::<SAFE>();
        }
        let e = lit.entry::<SAFE>(bits)?;
        if e & LITERAL != 0 {
            if !SAFE && *pos == self.limit {
                return Err(Error::Limit);
            }
            if !SAFE && !PACKED && *pos + SLACK > out.len() {
                *out = grow(core::mem::take(out), *pos + SLACK, self.limit)?;
            }
            #[allow(clippy::cast_possible_truncation)]
            let byte = (e >> 16) as u8;
            if PACKED && RECORD {
                if self.against.get(*pos) != Some(&byte) {
                    return Err(Error::Corrupt);
                }
                put(&mut self.tokens, Token::Literal(byte))?;
            } else if PACKED {
                put(&mut self.packed, u32::from(byte))?;
            } else {
                out[*pos] = byte;
                if RECORD {
                    put(&mut self.tokens, Token::Literal(byte))?;
                }
            }
            *pos += 1;
            return Ok(false);
        }
        if e & (END | INVALID) != 0 {
            if e & INVALID != 0 {
                return Err(Error::Corrupt);
            }
            return Ok(true);
        }
        if bits.n < 33 {
            bits.refill_if::<SAFE>();
        }
        let len = (e >> 16) as usize + bits.bits((e >> 8) & 15);
        if RECORD && len == 258 && e >> 16 == 227 {
            self.long_258 = true;
        }
        let e = dist.entry::<SAFE>(bits)?;
        if e & INVALID != 0 {
            return Err(Error::Corrupt);
        }
        let d = (e >> 16) as usize + bits.bits((e >> 8) & 15);
        if d > *pos {
            return Err(Error::Corrupt);
        }
        if !SAFE && len > self.limit - *pos {
            return Err(Error::Limit);
        }
        if PACKED && RECORD {
            // The copy's text is the text `d` back (the whole text compared, so overlapping
            // copies check as they repeat).
            let to = *pos + len;
            if to > self.against.len() || self.against[*pos..to] != self.against[*pos - d..to - d] {
                return Err(Error::Corrupt);
            }
            #[allow(clippy::cast_possible_truncation)]
            put(&mut self.tokens, Token::Copy { len: len as u16, dist: d as u16 })?;
            *pos += len;
            return Ok(false);
        }
        if PACKED {
            #[allow(clippy::cast_possible_truncation)]
            put(&mut self.packed, COPY | (len as u32) << 16 | d as u32)?;
            *pos += len;
            return Ok(false);
        }
        if RECORD {
            #[allow(clippy::cast_possible_truncation)]
            put(&mut self.tokens, Token::Copy { len: len as u16, dist: d as u16 })?;
        }
        if SAFE {
            copy_back(out, *pos, d, len);
        } else {
            if *pos + SLACK > out.len() {
                *out = grow(core::mem::take(out), *pos + SLACK, self.limit)?;
            }
            copy_back_call(out, *pos, d, len);
        }
        *pos += len;
        Ok(false)
    }
}

/// `out` made at least `need` bytes long (at most `limit + SLACK`): zeros written ahead of the
/// text in steps of at most 1 MiB, into room reserved by doubling (as [`crate::make_room`] makes
/// it); [`Error::Limit`] where it cannot grow (doubled past 1 GiB on 32-bit targets, it panicked,
/// "capacity overflow", C17).
#[cold]
#[inline(never)]
#[allow(clippy::disallowed_methods)] // within the room `make_room` made just before, or the capacity held
fn grow(mut out: Vec<u8>, need: usize, limit: usize) -> Result<Vec<u8>, Error> {
    let ahead = out.len().clamp(1 << 12, 1 << 20);
    let to = (out.len() + ahead).min(out.capacity()).min(limit.saturating_add(SLACK)).max(need);
    if to > out.capacity() {
        let more = to - out.len();
        crate::make_room(&mut out, more).ok_or(Error::Limit)?;
    }
    out.resize(to, 0);
    Ok(out)
}

/// Appends `item` to `v` (a block's record, a token: one at a time), growing it as a push does
/// where it is full, else as [`crate::make_room`] does past doubling; [`Error::Limit`] where it
/// cannot grow. A push's own doubling panicked past what a `Vec` holds ("capacity overflow":
/// 2^28 packed tokens and an empty stored block on 32-bit targets, within the container's 256
/// MiB of text; council round 13). The only check is the push's own.
#[inline(always)]
#[allow(clippy::disallowed_methods)] // within the room just made where full (`room_for_one`)
fn put<T>(v: &mut Vec<T>, item: T) -> Result<(), Error> {
    if v.len() == v.capacity() {
        room_for_one(v)?;
    }
    v.push(item);
    Ok(())
}

/// Room for one item more in a full `v` ([`put`]).
#[cold]
#[inline(never)]
fn room_for_one<T>(v: &mut Vec<T>) -> Result<(), Error> {
    crate::make_room(v, 1).ok_or(Error::Limit)
}

/// `copy_back` for the one-symbol path: out of line, its code once.
#[inline(never)]
fn copy_back_call(out: &mut [u8], pos: usize, dist: usize, len: usize) {
    copy_back(out, pos, dist, len);
}

/// By period (at most 16): the largest multiple of it up to 16, how far `copy_back` goes on
/// after each store of the repeated period.
const PATTERN_STEP: [usize; 17] = [0, 16, 16, 15, 16, 15, 12, 14, 16, 9, 10, 11, 12, 13, 14, 15, 16];

/// Repeats at `pos` the `len` (at most 258) bytes from `dist` back (at most `pos`; `SLACK`
/// bytes from `pos` writable), overlapping or not. Short copies and short periods are written
/// in 16-byte stores, up to 15 bytes past the copy's end.
#[inline(always)]
fn copy_back(out: &mut [u8], pos: usize, dist: usize, len: usize) {
    let from = pos - dist;
    if dist >= len {
        if len <= 32 {
            out.copy_within(from..from + 16, pos);
            if len > 16 {
                out.copy_within(from + 16..from + 32, pos + 16);
            }
        } else {
            out.copy_within(from..from + len, pos);
        }
        return;
    }
    let end = pos + len;
    if dist == 1 && len >= 64 {
        let b = out[from];
        out[pos..end].fill(b);
        return;
    }
    if dist <= 16 {
        // The period, repeated over a word: stored again and again, nothing loaded (loads of
        // what was just stored would wait for the stores).
        let word: [u8; 16] = out[from..from + 16].try_into().unwrap_or_default();
        let mut pattern = u128::from_le_bytes(word) & u128::MAX >> (128 - 8 * dist);
        let mut have = 8 * dist;
        while have < 128 {
            pattern |= pattern << have;
            have *= 2;
        }
        let mut to = pos;
        while to < end {
            out[to..to + 16].copy_from_slice(&pattern.to_le_bytes());
            to += PATTERN_STEP[dist];
        }
        return;
    }
    // A longer period: each move from what is already there, doubling.
    let mut to = pos;
    while to < end {
        let piece = (to - from).min(end - to);
        out.copy_within(from..from + piece, to);
        to += piece;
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
        assert_eq!(&*s.plain, b"abc");
        assert_eq!(s.consumed, stored.len());
        // Fixed codes: zlib's output for "a" at level 1 ("4b 04 00").
        let fixed = [0x4b, 0x04, 0x00];
        let s = inflate_tokens(&fixed, 100).expect("fixed");
        assert_eq!(&*s.plain, b"a");
        assert_eq!(s.tokens, [Token::Literal(b'a')]);
        assert!(matches!(s.blocks[0].coding, Coding::Fixed));
    }

    /// Threads that meet the fixed codes at once each may build the tables (`fixed_tables`): one
    /// copy is kept for all of them, the others are freed, and every thread decodes with it. (Under
    /// Miri, with `-Zmiri-many-seeds`, this checks the race's unsafe blocks: no use after free, no
    /// double free, no data race.)
    #[test]
    fn racing_threads_share_one_fixed_table() {
        // zlib's level 1 output for "a" (fixed codes), as in `stored_fixed_and_dynamic`.
        let fixed = [0x4b, 0x04, 0x00];
        let kept: Vec<usize> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        let s = inflate_tokens(&fixed, 100).expect("fixed");
                        assert_eq!((&*s.plain, &s.tokens[..]), (&b"a"[..], &[Token::Literal(b'a')][..]));
                        core::ptr::from_ref(fixed_tables()).addr()
                    })
                })
                .collect();
            threads.into_iter().map(|t| t.join().expect("thread")).collect()
        });
        assert!(kept.iter().all(|&k| k == kept[0]), "tables kept: {kept:x?}");
    }

    #[test]
    fn copies_match_a_byte_loop() {
        let start: Vec<u8> = (0..64u8).map(|i| i.wrapping_mul(37) % 251).collect();
        for dist in 1..=40 {
            for len in 3..=258 {
                let mut out = start.clone();
                out.resize(start.len() + SLACK, 0);
                copy_back(&mut out, start.len(), dist, len);
                let mut want = start.clone();
                for _ in 0..len {
                    want.push(want[want.len() - dist]);
                }
                assert_eq!(out[..want.len()], want[..], "dist {dist} len {len}");
            }
        }
    }

    #[test]
    fn errors() {
        assert_eq!(inflate(&[], 10), Err(Error::Truncated));
        // Cut short inside a block whose all-zero code is a copy (found by fuzzing): truncated at
        // once, not decoded on zeros until the limit.
        let cut = [5, 193, 65, 13, 0, 32, 12, 0, 49, 37, 220, 19, 117, 77, 48, 52, 49, 147, 70, 219];
        assert_eq!(inflate(&cut, 1 << 20), Err(Error::Truncated));
        assert_eq!(inflate_tokens(&cut, 1 << 20).map(|s| s.plain.len()), Err(Error::Truncated));
        assert_eq!(inflate_packed(&cut, 1 << 20).map(|p| p.len()), Err(Error::Truncated));
        assert_eq!(inflate(&[0x07], 10), Err(Error::Corrupt));
        assert_eq!(inflate(&[0x01, 3, 0, 0xfc, 0xff, b'a', b'b', b'c'], 2), Err(Error::Limit));
        assert_eq!(inflate(&[0x01, 3, 0, 0xfc, 0xff, b'a'], 10), Err(Error::Truncated));
    }

    #[test]
    fn room_follows_the_stream() {
        // 3 MB of plain text deflated, then data the stream does not take (the rest of an archive).
        let mut state = 1u32;
        let plain: Vec<u8> = (0..3_000_000u32)
            .map(|i| {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                if i % 4096 < 3000 { b'a' + (i % 7) as u8 } else { (state >> 24) as u8 }
            })
            .collect();
        let stream = crate::zlib::deflate(&plain, crate::zlib::Settings::default());
        let mut data = stream.clone();
        data.resize(stream.len() + (8 << 20), 0x55);
        for size in [None, Some(10), Some(plain.len()), Some(plain.len() * 2), Some(usize::MAX)] {
            let s = match size {
                Some(size) => inflate_sized(&data, 1 << 30, size),
                None => inflate(&data, 1 << 30),
            }
            .expect("inflates");
            assert!(s.plain == plain && s.consumed == stream.len(), "{size:?}");
            assert!((match &s.plain { Cow::Owned(v) => v.capacity(), Cow::Borrowed(b) => b.len() }) <= data.len().saturating_mul(MAX_RATIO).saturating_add(SLACK), "{size:?}");
        }
        // A short stream in long data: room for it, not for what the data could inflate to.
        let small = crate::zlib::deflate(&plain[..1000], crate::zlib::Settings::default());
        let mut data = small.clone();
        data.resize(small.len() + (8 << 20), 0x55);
        let s = inflate(&data, 1 << 30).expect("inflates");
        assert!(*s.plain == plain[..1000] && (match &s.plain { Cow::Owned(v) => v.capacity(), Cow::Borrowed(b) => b.len() }) <= FIRST_ROOM + SLACK);
    }

    /// Tokens taken against a given text are those taken with it written (stored, fixed and
    /// dynamic blocks, text and long runs), and a text one byte off, or one byte longer or
    /// shorter, is refused.
    #[test]
    fn tokens_of_a_given_text() {
        let mut state = 7u32;
        let plain: Vec<u8> = (0..400_000u32)
            .map(|i| {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                if i % 9000 < 6000 { b"the quick brown fox "[(i % 20) as usize] } else if i % 9000 < 7000 { b'z' } else { (state >> 24) as u8 }
            })
            .collect();
        for level in [0, 1, 6, 9] {
            let stream = crate::zlib::deflate(&plain, crate::zlib::Settings { level, ..crate::zlib::Settings::default() });
            let whole = inflate_tokens(&stream, 1 << 30).expect("inflates");
            let given = inflate_tokens_of(&stream, &plain).expect("makes the text");
            assert!(given.tokens == whole.tokens && given.blocks == whole.blocks && given.consumed == whole.consumed && given.long_258 == whole.long_258, "level {level}");
            assert_eq!(*given.plain, plain[..]);
            let mut off = plain.clone();
            off[123_457] ^= 1;
            assert_eq!(inflate_tokens_of(&stream, &off).map(|s| s.consumed), Err(Error::Corrupt), "level {level}");
            assert!(inflate_tokens_of(&stream, &plain[..plain.len() - 1]).is_err(), "level {level}");
            let mut longer = plain.clone();
            longer.push(0);
            assert!(inflate_tokens_of(&stream, &longer).is_err(), "level {level}");
        }
    }

    #[test]
    fn huffman_trees_reject_oversubscribed_and_incomplete_lengths() {
        // Direct Table::build checks (RFC 1951 §3.2.2):
        let mut table = Table::new(&LITLEN);
        // Three codes of length 1 exceed Kraft's bound (left = 2 - 3 = -1).
        assert_eq!(table.build(&[1, 1, 1], false, false), Err(Error::Corrupt));
        assert_eq!(table.build(&[1, 1, 1], true, true), Err(Error::Corrupt));
        // Over-subscribed at the maximum length 15 (left = -1 at loop exit, never doubles below -1).
        assert_eq!(table.build(&[1, 1, 15], false, false), Err(Error::Corrupt));
        assert_eq!(table.build(&[1, 1, 15], true, true), Err(Error::Corrupt));
        // Incomplete: single 1-bit code is refused unless `allow_single` is set.
        assert_eq!(table.build(&[1], false, false), Err(Error::Corrupt));
        assert_eq!(table.build(&[1], true, false), Ok(()));
        // Incomplete: two 2-bit codes (left = 2) are refused even with `allow_single`.
        assert_eq!(table.build(&[2, 2], true, true), Err(Error::Corrupt));
        // Empty: refused unless `allow_empty` is set.
        assert_eq!(table.build(&[0, 0], true, false), Err(Error::Corrupt));
        assert_eq!(table.build(&[0, 0], false, true), Ok(()));

        // Dynamic deflate block whose code-length Huffman tree is over-subscribed
        // (BFINAL=1, BTYPE=2, HLIT=0, HDIST=0, HCLEN=0, 4 cl lengths = [1, 1, 1, 0]).
        let mut bits = 0u64;
        let mut n = 0u32;
        let mut put = |val: u64, width: u32| {
            bits |= val << n;
            n += width;
        };
        put(1, 1); // BFINAL
        put(2, 2); // BTYPE = dynamic
        put(0, 5); // HLIT = 257
        put(0, 5); // HDIST = 1
        put(0, 4); // HCLEN = 4
        for cl in [1u64, 1, 1, 0] {
            put(cl, 3);
        }
        let stream = &bits.to_le_bytes()[..n.div_ceil(8) as usize];
        assert_eq!(inflate(stream, 64), Err(Error::Corrupt));
        assert_eq!(inflate_tokens(stream, 64).map(|s| s.consumed), Err(Error::Corrupt));
    }
}

#[cfg(kani)]
pub(crate) mod kani_access {
    use super::*;

    pub(crate) fn bits_check(data: &[u8], n1: u32, n2: u32) -> (u32, u32, usize, bool) {
        let mut b = Bits::new(data);
        b.refill();
        let v1 = b.take(n1);
        let v2 = b.take(n2);
        // Kani's targets are 64-bit: the count fits.
        #[allow(clippy::cast_possible_truncation)]
        (v1, v2, b.used() as usize, b.overrun())
    }

    pub(crate) fn decode_long_check(
        first: [u32; 16],
        index: [u16; 16],
        count: [u16; 16],
        sym: u16,
        empty: bool,
        buf: u64,
    ) -> Result<(u32, u32), Error> {
        let mut t = Table::new(&DISTANCES);
        t.first = first;
        t.index = index;
        t.count = count;
        t.empty = empty;
        t.symbols = [sym; 288];
        t.decode_long_here(buf)
    }

    pub(crate) fn stored_check(data: &[u8], pre_bits: u32, limit: usize) -> Result<(u8, u16, usize), Error> {
        let mut inf = Inflater::<false, true> {
            bits: Bits::new(data),
            out: Vec::new(),
            len: 0,
            limit,
            blocks: Vec::new(),
            tokens: Vec::new(),
            packed: Vec::with_capacity(1),
            long_258: false,
            against: &[],
        };
        let _ = inf.bits.take(pre_bits);
        match inf.stored()? {
            Coding::Stored { padding, len } => Ok((padding, len, inf.bits.pos)),
            _ => unreachable!(),
        }
    }

    pub(crate) fn copy_back_check(out: &mut [u8], pos: usize, dist: usize, len: usize) {
        copy_back(out, pos, dist, len);
    }
}

#[cfg(test)]
mod walked_tests {
    use super::*;

    /// A failed single-block compressed stream must still charge its decoded bytes and consumed
    /// input to `walked` (previously `Inflater::codes` dropped local `bits`/`pos` on `Err`).
    #[test]
    fn inflate_walked_counts_work_in_failed_compressed_block() {
        let plain = alloc::vec![0u8; 64 << 10];
        let deflated = crate::zlib::deflate(&plain, crate::zlib::Settings {
            level: 6,
            mem_level: 8,
            window_bits: 15,
            strategy: crate::zlib::Strategy::Default,
            tool: crate::zlib::Tool::Zlib,
        });
        let (mut oom, mut walked) = (false, 0);
        let err = inflate_walked(&deflated, 32 << 10, None, (&mut oom, &mut walked)).expect_err("over-limit inflate must fail");
        assert_eq!(err, Error::Limit);
        assert!(!oom, "logical limit must not set oom");
        assert!(walked >= 32 << 10, "expected walked >= 32 KiB on Limit, got {walked}");
        let (mut trunc_oom, mut trunc_walked) = (false, 0);
        let err = inflate_walked(&deflated[..deflated.len() - 4], 64 << 10, None, (&mut trunc_oom, &mut trunc_walked)).expect_err("truncated inflate must fail");
        assert_eq!(err, Error::Truncated);
        assert!(!trunc_oom, "truncation must not set oom");
        assert!(trunc_walked > 32 << 10, "expected walked > 32 KiB on Truncated, got {trunc_walked}");
    }

    /// Allocation failure inside `grow` sets `oom` whereas crossing `limit` does not (council r20, Opus E1).
    #[test]
    fn inflate_walked_distinguishes_oom_from_logical_limit() {
        let plain = alloc::vec![b'x'; 64 << 10];
        let deflated = crate::zlib::deflate(&plain, crate::zlib::Settings::default());
        crate::faults::fail(0);
        let (mut oom, mut walked) = (false, 0);
        let err = inflate_walked(&deflated, 128 << 10, None, (&mut oom, &mut walked)).expect_err("injected OOM must fail");
        assert_eq!(err, Error::Limit);
        assert!(oom, "make_room failure must set oom");
        assert!(walked > 0);
    }
}
