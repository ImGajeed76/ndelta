//! Corrections: what rebuilds a deflate stream that no zlib setting writes, from its plain
//! text. A zlib-like predictor (hash chains, lazy matching, a level's chain and lengths, as
//! [`crate::zlib`]) guesses each token from the text and the tokens before it; only where
//! the stream differs is anything coded, with an adaptive binary range coder: a flag per
//! token, and for a wrong guess the length and the place of the distance among the hash
//! chain's candidates. Blocks are coded by their kind and token count; a dynamic block's
//! header by whether it is the one zlib builds for the block's symbols, else its code
//! lengths in contexts of zlib's, and its code-length runs and code where they differ from
//! zlib's. The same predictor on the decoding side recovers the tokens, and they are written
//! with the stream's own codes.
//!
//! The approach is preflate's (Dirk Steinke's preflate and its Rust port `preflate-rs`):
//! predict with a deflate-like matcher, code the differences.
//!
//! What the corrections of a stream are made of (`stats`, `Stats`) is reported by research
//! builds only (`--cfg ndelta_research`): no part of the API.
//!
//! ```compile_fail,E0603
//! let _ = ndelta_deflate::correct::Stats::default();
//! ```

use alloc::vec;
use alloc::vec::Vec;

use crate::Error;
use crate::inflate::{CL_ORDER, COPY, Coding, Header, STORED, Stream, Token, inflate_tokens, pack};
use crate::rc::{Decoder, Encoder, Number, Prob, Tree, prob};
use crate::trees::{
    BASE_DIST, BASE_LENGTH, BitWriter, Blocks, EXTRA_DBITS, EXTRA_LBITS, LENGTH_CODE, STATIC_DCODE,
    STATIC_DLEN, STATIC_LCODE, STATIC_LLEN, dist_code, reverse,
};

/// First byte of corrections.
const VERSION: u8 = 1;
/// The version of corrections that guess from a base stream too.
const VERSION_BASE: u8 = 2;
const WINDOW: usize = 1 << 15;
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 258;
const TOO_FAR: usize = 4096;
/// Size of the three-byte chains' table (`Predictor::head3`).
const FALLBACK_BITS: u32 = 15;
/// Candidates walked to place a distance the guess got wrong.
const HOPS: usize = 256;
/// Streams with at most this much plain text have their best `FULL_TRIES` settings coded in
/// full, the smallest kept.
const FULL_TRY_MAX: usize = 8 << 20;
const FULL_TRIES: usize = 3;
/// Plain bytes over which the predictor's settings are chosen.
const TRIAL: usize = 1 << 18;

/// zlib's level table (good, lazy, nice, chain), levels 1–9.
const LEVELS: [(usize, usize, usize, usize); 9] = [
    (4, 4, 8, 4),
    (4, 5, 16, 8),
    (4, 6, 32, 32),
    (4, 4, 16, 16),
    (8, 16, 32, 32),
    (8, 16, 128, 128),
    (8, 32, 128, 256),
    (32, 128, 258, 1024),
    (32, 258, 258, 4096),
];

/// The predictor's settings.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Params {
    /// zlib's good, lazy and nice lengths and chain length (`LEVELS`), here free.
    good: u16,
    lazy: u16,
    nice: u16,
    chain: u16,
    /// Lazy matching (zlib's levels 4–9); without it strings inside matches longer than
    /// `lazy` are not inserted (levels 1–3).
    slow: bool,
    hash_bits: u8,
    too_far: bool,
    filtered: bool,
    /// Strings hashed by four bytes, no matches of three (as zlib forks with a CRC hash,
    /// Chromium's, which Node uses).
    four: bool,
    /// The window: matches reach `(1 << window_bits) - 262` back (9–15), or all of 32 KiB
    /// (16: encoders that keep no lookahead margin, as libdeflate).
    window_bits: u8,
    /// Three bytes hashed as miniz does (`v ^ v >> 17` of their little-endian value).
    miniz: bool,
    /// Three-byte matches are dropped from 8192 back, not 4096 (miniz's normal levels).
    far_8k: bool,
    /// The chain length counts probes as miniz does: a candidate whose two bytes at the end
    /// of the best match agree, or three that do not.
    probes: bool,
    /// miniz's fastest level: one probe of the hash table (entries of 16-bit positions, 0
    /// where none), a match of three bytes or more there unless it is three from 8 KiB back,
    /// none where fewer than four bytes are left. Its strings are entered at each token's
    /// start only (`lazy` below 3).
    mfast: bool,
    /// The dynamic blocks' codes built as miniz builds them (not as zlib does).
    miniz_trees: bool,
}

/// The longest chain the predictor walks (twice zlib's level 9): it bounds the rebuild's work.
const MAX_CHAIN: u16 = 8192;

impl Params {
    /// zlib's level (1–9) with the other settings.
    #[allow(clippy::cast_possible_truncation)]
    fn level(level: u8, hash_bits: u8, too_far: bool, filtered: bool, four: bool, window_bits: u8) -> Self {
        let (good, lazy, nice, chain) = LEVELS[usize::from(level) - 1];
        Self {
            good: good as u16,
            lazy: lazy as u16,
            nice: nice as u16,
            chain: chain as u16,
            slow: level >= 4,
            hash_bits,
            too_far,
            filtered,
            four,
            window_bits,
            miniz: false,
            far_8k: false,
            probes: false,
            mfast: false,
            miniz_trees: false,
        }
    }

    /// The level of zlib's table these lengths, chain and lazy matching are, if any.
    fn table_level(self) -> Option<u8> {
        (1..=9u8).find(|&l| {
            let t = Self::level(l, self.hash_bits, self.too_far, self.filtered, self.four, self.window_bits);
            (t.good, t.lazy, t.nice, t.chain, t.slow) == (self.good, self.lazy, self.nice, self.chain, self.slow)
        })
    }

    /// The settings, and `flags` (how wrong guesses are coded): zlib's table level (or 0 and
    /// the four lengths), a flags byte, the hash and window bits.
    #[allow(clippy::disallowed_methods)] // the parameters: a few bytes
    fn write(self, out: &mut Vec<u8>, flags: bool) {
        if let Some(l) = self.table_level() {
            out.push(l);
        } else {
            out.push(0);
            for v in [self.good, self.lazy, self.nice, self.chain] {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        out.extend_from_slice(&[
            u8::from(self.too_far)
                | u8::from(self.filtered) << 1
                | u8::from(self.four) << 2
                | u8::from(self.slow) << 3
                | u8::from(self.miniz) << 4
                | u8::from(flags) << 5
                | u8::from(self.far_8k) << 6
                | u8::from(self.probes) << 7,
            self.hash_bits | u8::from(self.mfast) << 7,
            self.window_bits | u8::from(self.miniz_trees) << 7,
        ]);
    }

    /// The bytes [`Params::write`] writes.
    fn width(self) -> usize {
        if self.table_level().is_some() { 4 } else { 12 }
    }

    /// The settings and the flags of [`Params::write`], and the bytes they took.
    fn read(data: &[u8]) -> Option<(Self, bool, usize)> {
        let level = *data.first()?;
        let (lengths, at) = if level == 0 {
            let d = data.get(1..9)?;
            let v = |i: usize| u16::from_le_bytes([d[2 * i], d[2 * i + 1]]);
            (Some([v(0), v(1), v(2), v(3)]), 9)
        } else {
            (None, 1)
        };
        let &[flags, hash_byte, window_byte] = data.get(at..)?.first_chunk::<3>()?;
        let (hash_bits, window_bits) = (hash_byte & 0x7f, window_byte & 0x7f);
        let mut p = Self {
            good: 0,
            lazy: 0,
            nice: 0,
            chain: 0,
            slow: flags & 8 != 0,
            hash_bits,
            too_far: flags & 1 != 0,
            filtered: flags & 2 != 0,
            four: flags & 4 != 0,
            window_bits,
            miniz: flags & 16 != 0,
            far_8k: flags & 64 != 0,
            probes: flags & 128 != 0,
            mfast: hash_byte & 0x80 != 0,
            miniz_trees: window_byte & 0x80 != 0,
        };
        match lengths {
            Some([good, lazy, nice, chain]) => (p.good, p.lazy, p.nice, p.chain) = (good, lazy, nice, chain),
            None if level <= 9 => {
                let t = Self::level(level, hash_bits, p.too_far, p.filtered, p.four, window_bits);
                (p.good, p.lazy, p.nice, p.chain) = (t.good, t.lazy, t.nice, t.chain);
                if p.slow != t.slow {
                    return None;
                }
            }
            None => return None,
        }
        p.valid().then_some((p, flags & 32 != 0, at + 3))
    }

    /// Whether [`Params::read`] takes these settings (the encoder tries no others).
    fn valid(self) -> bool {
        !(self.four && self.miniz)
            && !(self.mfast && (self.slow || self.probes))
            && (8..=16).contains(&self.hash_bits)
            && (9..=16).contains(&self.window_bits)
            && usize::from(self.nice) <= MAX_MATCH
            && self.nice >= 3
            && usize::from(self.lazy) <= MAX_MATCH
            && usize::from(self.good) <= MAX_MATCH
            && (1..=MAX_CHAIN).contains(&self.chain)
    }
}

/// A match: length, distance.
type Match = (usize, usize);
/// The search lazy matching made at the next position: position, length it had to beat,
/// result.
type Carry = (usize, usize, Option<Match>);

/// A zlib-like guess at each token of the plain text.
struct Predictor<'a> {
    plain: &'a [u8],
    head: Vec<u32>,
    prev: Vec<u32>,
    /// Chains of every position by its three bytes, apart from the predictor's own: where a
    /// wrong guess's distance is looked for after them.
    head3: Vec<u32>,
    prev3: Vec<u32>,
    inserted3: usize,
    mask: usize,
    shift: u32,
    /// Positions below this are in the chains (or deliberately left out).
    inserted: usize,
    good: usize,
    lazy: usize,
    nice: usize,
    chain: usize,
    slow: bool,
    max_dist: usize,
    p: Params,
    /// The search at the next position made for lazy matching: position, length it had to
    /// beat, result.
    carry: Option<Carry>,
    /// The end of the text miniz's fastest level has read ahead (`Params::mfast`): 4096
    /// bytes from where fewer than four were left.
    read_end: usize,
    /// Why the last guess is what it is (`WHY` contexts): no match, a match a filter
    /// dropped, a better one next (lazy), or a match of some length.
    why: usize,
    /// Where a guess made ahead looked one position on (lazy matching), which put the string
    /// there into the chains.
    lazy_at: Option<usize>,
}

/// A guess of the predictor made ahead ([`rebuild_reusing_with`]): at `pos`, with the match
/// `carry_in` carried there by lazy matching, the guess, its reason and the carry it leaves
/// (`out_len`, 0 for none, and `out_match`). Matches packed by `pack_match`.
#[derive(Clone, Copy, Debug)]
pub struct Ahead {
    pos: u32,
    carry_in: u32,
    guess: u32,
    out_match: u32,
    out_len: u16,
    why: u8,
}

/// Whether the guesses made ahead for `len` plain bytes (one [`Ahead`] a step of the predictor,
/// at most one a byte) are made: where their table could take more than half of what a `Vec`
/// holds, the rebuild guesses as it goes instead (the same stream, more slowly). On 32-bit
/// targets the table, 20 bytes a step, passed that from 107 million steps (and its pieces'
/// doubling from 67 million a piece) and panicked ("capacity overflow"; council round 13 sweep).
fn ahead_fits(len: usize) -> bool {
    len.saturating_mul(size_of::<Ahead>()) <= isize::MAX.unsigned_abs() / 2
}

/// A match as length and distance in one word; 0 for none (lengths are at least 3).
#[allow(clippy::cast_possible_truncation)]
fn pack_match(m: Option<Match>) -> u32 {
    m.map_or(0, |(len, dist)| (len as u32) << 16 | dist as u32)
}

fn unpack_match(v: u32) -> Option<Match> {
    (v != 0).then_some(((v >> 16) as usize, (v & 0xffff) as usize))
}

/// The predictor's guesses along its own parse of `plain[range]` (each guess taken as right).
#[allow(clippy::cast_possible_truncation)]
#[allow(clippy::disallowed_methods)] // one a predictor step of the piece, only where `ahead_fits` (20 bytes a byte within `isize::MAX / 2`)
fn guesses_ahead(plain: &[u8], p: Params, range: core::ops::Range<usize>) -> Vec<Ahead> {
    let mut pr = Predictor::new(plain, p);
    let mut out = Vec::new();
    let mut pos = range.start;
    while pos < range.end {
        let carry_in = pack_match(pr.carried(pos));
        let guess = pr.predict(pos);
        let (out_len, out_match) = match pr.carry {
            Some((_, len, m)) => (len as u16, pack_match(m)),
            None => (0, 0),
        };
        out.push(Ahead { pos: pos as u32, carry_in, guess: pack_match(guess), out_match, out_len, why: pr.why as u8 });
        let len = guess.map_or(1, |g| g.0);
        pr.advance(pos, len);
        pos += len;
    }
    out
}

/// Where each token of `stream` starts in its plain text.
#[allow(clippy::disallowed_methods)] // one a token of a stream held
fn token_starts(stream: &Stream) -> Vec<usize> {
    let mut out = Vec::with_capacity(stream.tokens.len());
    let mut pos = 0;
    for b in &stream.blocks {
        if let Coding::Stored { len, .. } = b.coding {
            pos += usize::from(len);
            continue;
        }
        for &t in &stream.tokens[b.tokens.clone()] {
            out.push(pos);
            pos += token_len(t);
        }
    }
    out
}

/// The wrong guesses of [`guesses_in`] within the stretches `ranges` only (tokens starting
/// in one; `starts` from [`token_starts`]), as many as `cap` and one more at most. Before a
/// stretch, lazy matching starts afresh and the chains are filled from the window before it
/// (tokens ending farther back are left out of them).
#[allow(clippy::disallowed_methods)] // encoder: the wrong guesses within `cap`
fn sampled_guesses(stream: &Stream, p: Params, cap: usize, ranges: &[(usize, usize)], starts: &[usize]) -> Vec<Wrong> {
    let mut pr = Predictor::new(&stream.plain, p);
    let mut out = Vec::new();
    // The tokens to guess: those starting in some stretch, in runs.
    let inside = |pos: usize| ranges.iter().any(|&(from, to)| pos >= from && pos < to);
    let mut k = 0;
    while k < starts.len() {
        if !inside(starts[k]) {
            // The next token in a stretch.
            let next = ranges.iter().filter(|r| r.1 > starts[k]).map(|r| starts.partition_point(|&s| s < r.0.max(starts[k]))).min();
            let Some(next) = next.filter(|&n| n < starts.len()) else { return out };
            // A token left out ends where the chains start, unless a stretch starts within the
            // window after it: grouped by the next stretch's start, the last such of each.
            let mut lo = k;
            while lo < next {
                let from = ranges.iter().map(|r| r.0).filter(|&f| f > starts[lo]).min().unwrap_or(usize::MAX);
                let hi = lo + starts[lo..next].partition_point(|&s| s < from);
                let far = starts[lo..hi].partition_point(|&s| s.saturating_add(WINDOW) < from);
                if far > 0 {
                    let last = lo + far - 1;
                    pr.inserted = pr.inserted.max(starts[last] + token_len(stream.tokens[last]));
                }
                lo = hi;
            }
            pr.carry = None;
            k = next;
            continue;
        }
        let (pos, t) = (starts[k], stream.tokens[k]);
        let guess = pr.predict(pos);
        let actual = match t {
            Token::Literal(_) => None,
            Token::Copy { len, dist } => Some((usize::from(len), usize::from(dist))),
        };
        if guess != actual {
            out.push(Wrong { index: k, guess, actual, try_guess: false, hop: 0, candidates: 0 });
            if out.len() > cap {
                return out;
            }
        }
        pr.advance(pos, token_len(t));
        k += 1;
    }
    out
}

/// Contexts of the right-guess flags (`Predictor::why`, and guesses from a base stream).
const WHY: usize = 7;
const FOLLOWED: usize = 6;

impl<'a> Predictor<'a> {
    #[allow(clippy::disallowed_methods)] // predictor tables: a hash of 2^`hash_bits` and `WINDOW` chains
    fn new(plain: &'a [u8], p: Params) -> Self {
        let (good, lazy, nice, chain) = (usize::from(p.good), usize::from(p.lazy), usize::from(p.nice), usize::from(p.chain));
        Self {
            plain,
            head: vec![0; 1 << p.hash_bits],
            prev: vec![0; WINDOW],
            head3: vec![0; 1 << FALLBACK_BITS],
            prev3: vec![0; WINDOW],
            inserted3: 0,
            mask: (1 << p.hash_bits) - 1,
            shift: u32::from(p.hash_bits).div_ceil(3),
            inserted: 0,
            good,
            lazy,
            nice,
            chain,
            slow: p.slow,
            max_dist: if p.window_bits > 15 { WINDOW } else { (1 << p.window_bits) - (MAX_MATCH + MIN_MATCH + 1) },
            p,
            carry: None,
            read_end: 0,
            why: 0,
            lazy_at: None,
        }
    }

    /// Bytes a string needs to be hashed (and a match to be found).
    const fn min(&self) -> usize {
        if self.p.four { 4 } else { MIN_MATCH }
    }

    #[inline(always)]
    fn hash(&self, at: usize) -> usize {
        if self.p.four {
            let mut b = [0; 4];
            b.copy_from_slice(&self.plain[at..at + 4]);
            let b = u32::from_le_bytes(b);
            return (b.wrapping_mul(0x9e37_79b1) >> (32 - self.p.hash_bits)) as usize;
        }
        let b = &self.plain[at..at + 3];
        if self.p.miniz {
            let v = usize::from(b[0]) | usize::from(b[1]) << 8 | usize::from(b[2]) << 16;
            return (v ^ (v >> 17)) & self.mask;
        }
        ((usize::from(b[0]) << (2 * self.shift)) ^ (usize::from(b[1]) << self.shift) ^ usize::from(b[2])) & self.mask
    }

    fn insert_upto(&mut self, end: usize) {
        // Strings farther back than any search reaches (from `end - 1` on) are left out: the
        // chains are the same within reach. (miniz's fastest level reaches all: its table's
        // positions wrap.)
        if !self.p.mfast {
            self.inserted = self.inserted.max(end.saturating_sub(WINDOW + 1));
        }
        while self.inserted < end {
            let at = self.inserted;
            if at + self.min() <= self.plain.len() {
                let h = self.hash(at);
                self.prev[at & (WINDOW - 1)] = self.head[h];
                #[allow(clippy::cast_possible_truncation)]
                {
                    self.head[h] = at as u32 + 1;
                }
            }
            self.inserted += 1;
        }
    }

    /// The match length at `dist` back from `pos`.
    /// Whether the byte at `at` is the one `dist` before it (both in the text: `get`, so that
    /// no read needs a bounds check).
    fn same(&self, at: usize, dist: usize) -> bool {
        self.plain.get(at) == self.plain.get(at.wrapping_sub(dist))
    }

    fn length_at(&self, pos: usize, dist: usize) -> usize {
        let end = (pos + MAX_MATCH).min(self.plain.len());
        common(&self.plain[pos..end], &self.plain[pos - dist..])
    }

    /// zlib's `longest_match`: the first candidate of the longest match longer than
    /// `prev_len`.
    fn search(&self, pos: usize, prev_len: usize) -> Option<(usize, usize)> {
        if pos + self.min() > self.plain.len() {
            return None;
        }
        if self.p.probes {
            return self.search_probes(pos, prev_len);
        }
        if self.p.mfast {
            return self.search_mfast(pos);
        }
        let prev_len = prev_len.max(self.min() - 1);
        let mut chain = if prev_len >= self.good { self.chain >> 2 } else { self.chain };
        let nice = self.nice.min(self.plain.len() - pos);
        let (mut best, mut best_dist) = (prev_len, 0);
        let mut link = self.head[self.hash(pos)];
        while link != 0 && chain > 0 {
            let c = link as usize - 1;
            if c >= pos {
                link = self.prev[c & (WINDOW - 1)];
                if link as usize > c {
                    break;
                }
                continue;
            }
            let dist = pos - c;
            if dist > self.max_dist {
                break;
            }
            // As zlib: a candidate that differs at the byte that would make it longer is
            // passed over without comparing the rest.
            let at = pos + best;
            if at < self.plain.len() && !(self.same(at, dist) && self.same(at - 1, dist) && self.same(pos, dist)) {
                chain -= 1;
                link = self.prev[c & (WINDOW - 1)];
                if link as usize > c {
                    break;
                }
                continue;
            }
            let len = self.length_at(pos, dist);
            if len > best {
                best = len;
                best_dist = dist;
                if len >= nice {
                    break;
                }
            }
            chain -= 1;
            link = self.prev[c & (WINDOW - 1)];
            if link as usize > c {
                break;
            }
        }
        (best_dist > 0).then_some((best, best_dist))
    }

    /// At a token's start: miniz's fastest level reads 4096 bytes ahead where fewer than four
    /// are left.
    fn read_ahead(&mut self, pos: usize) {
        if self.p.mfast && self.read_end < pos + 4 {
            self.read_end = (pos + 4096).min(self.plain.len());
        }
    }

    /// miniz's fastest level's one probe ([`Params::mfast`]): the distance from the 16-bit
    /// position its table holds (wrapped), within the text so far and the window less what
    /// it has read ahead, the match within what it has read ahead.
    fn search_mfast(&self, pos: usize) -> Option<(usize, usize)> {
        if pos + 4 > self.read_end {
            return None;
        }
        let entry = (self.head[self.hash(pos)] as usize).saturating_sub(1);
        let dist = pos.wrapping_sub(entry) & 0xffff;
        // Its dictionary holds the window less what it has read ahead.
        if dist == 0 || dist > pos.min(WINDOW - (self.read_end - pos)) {
            return None;
        }
        let len = self.length_at(pos, dist).min(self.read_end - pos);
        (len > MIN_MATCH || (len == MIN_MATCH && dist < 2 * TOO_FAR)).then_some((len, dist))
    }

    /// miniz's `find_match`: the probes of its probe number `chain` (fewer from the good length
    /// on), each a candidate whose bytes at the end of the best match agree, or three chain
    /// steps.
    fn search_probes(&self, pos: usize, prev_len: usize) -> Option<(usize, usize)> {
        let n = self.plain.len();
        let max = MAX_MATCH.min(n - pos);
        let mut best = prev_len.max(self.min() - 1);
        if best >= max {
            return None;
        }
        // miniz's counts from its level's probe number (`chain` here).
        let probes_of = |n: usize| 1 + n.div_ceil(3);
        let mut probes = if best >= self.good { probes_of(self.chain >> 2) } else { probes_of(self.chain) };
        let mut best_dist = 0;
        let mut link = self.head[self.hash(pos)];
        'probe: loop {
            probes -= 1;
            if probes == 0 {
                break;
            }
            let mut found = None;
            for _ in 0..3 {
                let c = match (link as usize).checked_sub(1) {
                    Some(c) if c < pos && pos - c <= self.max_dist => c,
                    _ => break 'probe,
                };
                let next = self.prev[c & (WINDOW - 1)];
                link = if next as usize > c { 0 } else { next };
                let dist = pos - c;
                let at = pos + best;
                if at < n && self.same(at, dist) && self.same(at - 1, dist) {
                    found = Some(dist);
                    break;
                }
            }
            let Some(dist) = found else { continue };
            if !(self.same(pos, dist) && self.same(pos + 1, dist)) {
                continue;
            }
            let len = self.length_at(pos, dist);
            if len > best {
                best = len;
                best_dist = dist;
                if len >= max.min(self.nice) {
                    break;
                }
            }
        }
        (best_dist > 0).then_some((best, best_dist))
    }

    /// A match zlib drops (filtered, or three bytes from far).
    fn keep(&self, m: Option<(usize, usize)>) -> Option<(usize, usize)> {
        m.filter(|&(len, dist)| {
            !(self.slow && ((self.p.filtered && len <= 5) || (self.p.too_far && len == MIN_MATCH && dist > if self.p.far_8k { 2 * TOO_FAR } else { TOO_FAR })))
        })
    }

    /// The guess at `pos`: a match (length, distance) or a literal.
    fn predict(&mut self, pos: usize) -> Option<(usize, usize)> {
        self.read_ahead(pos);
        let n = self.plain.len();
        self.why = 0;
        if pos + self.min() > n {
            return None;
        }
        self.insert_upto(pos);
        let m0 = match self.carry.take() {
            Some((at, _, Some(m))) if at == pos => Some(m),
            _ => {
                let found = self.search(pos, MIN_MATCH - 1);
                let kept = self.keep(found);
                self.why = usize::from(found.is_some() && kept.is_none());
                kept
            }
        };
        let (len, _) = m0?;
        self.why = 3 + usize::from(len >= 8) + usize::from(len >= 32);
        if !self.slow || len >= self.lazy || pos + 1 + self.min() > n {
            return m0;
        }
        self.insert_upto(pos + 1);
        let m1 = self.keep(self.search(pos + 1, len));
        self.carry = Some((pos + 1, len, m1));
        if m1.is_some() {
            self.why = 2;
            None
        } else {
            m0
        }
    }

    /// After the token at `pos` of `len` bytes.
    /// The match a lazy step carried to `pos`, which [`Predictor::predict`] takes there.
    fn carried(&self, pos: usize) -> Option<Match> {
        match self.carry {
            Some((at, _, Some(m))) if at == pos => Some(m),
            _ => None,
        }
    }

    /// [`Predictor::predict`], or the guess noted ahead for `pos` in this lazy state (the
    /// guesses `ahead` in order of position, `next` the first not passed yet).
    fn predict_or_take(&mut self, pos: usize, ahead: &[Ahead], next: &mut usize) -> Option<Match> {
        while ahead.get(*next).is_some_and(|a| (a.pos as usize) < pos) {
            *next += 1;
        }
        if let Some(a) = ahead.get(*next).filter(|a| a.pos as usize == pos && unpack_match(a.carry_in) == self.carried(pos)) {
            self.why = usize::from(a.why);
            self.carry = (a.out_len > 0).then(|| (pos + 1, usize::from(a.out_len), unpack_match(a.out_match)));
            // The chains are filled when next needed (a wrong guess's candidates walk them,
            // with the string at `pos` in them after a lazy step, as the guess leaves them).
            self.lazy_at = self.carry.is_some().then_some(pos);
            return unpack_match(a.guess);
        }
        self.predict(pos)
    }

    fn advance(&mut self, pos: usize, len: usize) {
        self.read_ahead(pos);
        if !self.slow && len > self.lazy {
            // zlib's fast levels insert no strings inside long matches.
            self.insert_upto(pos + 1);
            self.inserted = self.inserted.max(pos + len);
        }
    }

    /// The distances of the chain at `pos` (up to `HOPS` of them) whose match is at least
    /// `len` long, `skip` left out.
    fn hash3(&self, at: usize) -> usize {
        let [b0, b1, b2] = self.plain.get(at..).and_then(<[u8]>::first_chunk::<3>).copied().unwrap_or_default();
        let b = u32::from(b0) | u32::from(b1) << 8 | u32::from(b2) << 16;
        (b.wrapping_mul(0x9e37_79b1) >> (32 - FALLBACK_BITS)) as usize
    }

    /// The distances of the chain at `pos` (up to `HOPS` of them), then of the three-byte
    /// chain, whose match is at least `len` long, `skip` left out.
    fn candidates(&mut self, pos: usize, len: usize, skip: usize) -> Vec<usize> {
        // (After a guess from a base stream or made ahead, the chains are filled only now.)
        if pos + self.min() <= self.plain.len() && self.lazy_at == Some(pos) {
            self.insert_upto(pos + 1);
        }
        self.insert_upto(pos);
        let mut out = Vec::new();
        let n = self.plain.len();
        if pos + self.min() <= n {
            self.walk(self.head[self.hash(pos)], &self.prev, pos, len, skip, &mut out);
        }
        if pos + MIN_MATCH > n {
            return out;
        }
        self.inserted3 = self.inserted3.max(pos.saturating_sub(WINDOW + 1));
        while self.inserted3 < pos {
            let at = self.inserted3;
            if at + MIN_MATCH <= n {
                let h = self.hash3(at);
                self.prev3[at & (WINDOW - 1)] = self.head3[h];
                #[allow(clippy::cast_possible_truncation)]
                {
                    self.head3[h] = at as u32 + 1;
                }
            }
            self.inserted3 += 1;
        }
        let mut more = Vec::new();
        self.walk(self.head3[self.hash3(pos)], &self.prev3, pos, len, skip, &mut more);
        // The primary chain's in their order, then the others not among them.
        // (A chain's distances differ from each other: only the primary's are looked up.)
        let mut seen = out.clone();
        seen.sort_unstable();
        out.extend(more.into_iter().filter(|d| seen.binary_search(d).is_err()));
        out
    }

    #[allow(clippy::disallowed_methods)] // one a hop: fewer than `HOPS` (256)
    fn walk(&self, mut link: u32, prev: &[u32], pos: usize, len: usize, skip: usize, out: &mut Vec<usize>) {
        let mut hops = 0;
        while link != 0 && hops < HOPS {
            let c = link as usize - 1;
            hops += 1;
            if c < pos {
                let dist = pos - c;
                if dist > WINDOW {
                    break;
                }
                // The last byte the match needs first: most candidates fail there.
                let end = pos + len - 1;
                if dist != skip && end < self.plain.len() && self.same(end, dist) && self.length_at(pos, dist) >= len {
                    out.push(dist);
                }
            }
            link = prev[c & (WINDOW - 1)];
            if link as usize > c {
                break;
            }
        }
    }
}

/// The length of the bytes `a` and `b` (of the same length) end with alike.
fn common_suffix(a: &[u8], b: &[u8]) -> usize {
    let mut n = 0;
    for (x, y) in a.rchunks(8).zip(b.rchunks(8)) {
        if x != y {
            return n + x.iter().rev().zip(y.iter().rev()).take_while(|(p, q)| p == q).count();
        }
        n += x.len();
    }
    n
}

fn common(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    crate::zlib::common(&a[..n], &b[..n])
}

/// Adaptive probabilities of the corrections.
struct Model {
    is_literal: [Prob; 2],
    same_len: [Prob; 2],
    len: [Tree; 2],
    same_dist: [Prob; 2],
    hop: [Number; 2],
    kind: [Tree; 4],
    last: [Prob; 3],
    same_count: [Prob; 3],
    count: Number,
    count_zeros: Tree,
    run_length: Number,
    right: [[Prob; 2]; WHY],
    same_stored: Prob,
    padding: Number,
    tail: Number,
    same_header: Prob,
    same_codes: Prob,
    lengths: Vec<Tree>,
    same_runs: Prob,
    run: Tree,
    same_cl: Prob,
}

impl Model {
    fn new() -> Self {
        Self {
            is_literal: [prob(); 2],
            same_len: [prob(); 2],
            len: [Tree::new(8), Tree::new(8)],
            same_dist: [prob(); 2],
            hop: [Number::new(), Number::new()],
            kind: [Tree::new(2), Tree::new(2), Tree::new(2), Tree::new(2)],
            last: [prob(); 3],
            same_count: [prob(); 3],
            count: Number::new(),
            count_zeros: Tree::new(5),
            run_length: Number::new(),
            right: [[prob(); 2]; WHY],
            same_stored: prob(),
            padding: Number::new(),
            tail: Number::new(),
            same_header: prob(),
            same_codes: prob(),
            lengths: (0..17).map(|_| Tree::new(4)).collect(),
            same_runs: prob(),
            run: Tree::new(5),
            same_cl: prob(),
        }
    }
}

fn kind_of(c: &Coding) -> u32 {
    match c {
        Coding::Stored { .. } => 0,
        Coding::Fixed => 1,
        Coding::Dynamic(_) => 2,
    }
}

fn token_len(t: Token) -> usize {
    match t {
        Token::Literal(_) => 1,
        Token::Copy { len, .. } => usize::from(len),
    }
}

fn guess_kind(g: Option<(usize, usize)>) -> usize {
    match g {
        None => 0,
        Some((len, _)) if len < 16 => 1,
        Some(_) => 2,
    }
}

/// Symbol frequencies of a block's tokens (the end of block counted).
fn frequencies(tokens: &[Token]) -> ([u32; 286], [u32; 30]) {
    let (mut lit, mut dist) = ([0u32; 286], [0u32; 30]);
    lit[256] = 1;
    for &t in tokens {
        match t {
            Token::Literal(b) => lit[usize::from(b)] += 1,
            Token::Copy { len, dist: d } => {
                // Codes clamped to theirs (a no-op), so that no index needs a check.
                lit[257 + usize::from(LENGTH_CODE[(usize::from(len) - 3) % 256]).min(28)] += 1;
                dist[dist_code(usize::from(d) - 1).min(29)] += 1;
            }
        }
    }
    (lit, dist)
}

// Public only in research builds, with `stats`, which returns it (and alone sets its settings'
// name): the counters are no API.
#[cfg_attr(not(ndelta_research), allow(unreachable_pub, dead_code))]
mod made_of {
    use alloc::string::String;

    /// What the corrections of a stream are made of (research).
    #[derive(Clone, Debug, Default)]
    pub struct Stats {
        /// Tokens, and the wrong guesses: literal guessed, match came; match guessed, literal
        /// came; match guessed, another length; another distance; distances not on the chain.
        pub tokens: usize,
        #[allow(missing_docs)]
        pub lit_for_match: usize,
        #[allow(missing_docs)]
        pub match_for_lit: usize,
        #[allow(missing_docs)]
        pub other_len: usize,
        #[allow(missing_docs)]
        pub other_dist: usize,
        #[allow(missing_docs)]
        pub off_chain: usize,
        /// Blocks, dynamic headers not zlib's, of those with other code lengths.
        pub blocks: usize,
        #[allow(missing_docs)]
        pub other_headers: usize,
        #[allow(missing_docs)]
        pub other_lengths: usize,
        /// The predictor's settings.
        pub settings: String,
        /// Bytes of runs of right guesses, of wrong guesses, of blocks (kinds, counts), of
        /// dynamic headers.
        #[allow(missing_docs)]
        pub cost: [f64; 4],
        #[allow(missing_docs)]
        pub followed: usize,
        #[allow(missing_docs)]
        pub followed_wrong: usize,
        #[allow(missing_docs)]
        pub untrusted: [usize; 2],
    }
}
#[cfg(ndelta_research)]
pub use made_of::Stats;
#[cfg(not(ndelta_research))]
use made_of::Stats;

/// A base stream for [`corrections_reusing`]: its plain text, its tokens (packed, stored
/// blocks among them: `inflate::inflate_packed`), where every 64th starts, and the tokens
/// found by the bytes around their start.
#[derive(Debug)]
pub struct Base<'a> {
    plain: &'a [u8],
    tokens: Vec<u32>,
    starts: Vec<u32>,
    table: Vec<u32>,
    bits: u32,
}

/// Bytes before and after a token's start that find it ...
const KEY_BEFORE: usize = 8;
const KEY_AFTER: usize = 8;
/// ... and that must be the same where it is followed from.
const SAME_BEFORE: usize = 32;
const SAME_AFTER: usize = 16;

/// The plain bytes of a packed token or stored block.
const fn packed_len(v: u32) -> usize {
    if v & COPY != 0 {
        ((v >> 16) & 0x1ff) as usize
    } else if v & STORED != 0 {
        (v & 0xffff) as usize
    } else {
        1
    }
}

impl<'a> Base<'a> {
    /// The base stream inflated with its tokens (none if it is too large to follow, or a block's
    /// token range is not within its tokens).
    #[must_use]
    #[allow(clippy::disallowed_methods)] // the stream's tokens and block starts, held, packed exactly
    pub fn new(stream: &'a Stream) -> Option<Self> {
        let mut packed = Vec::with_capacity(stream.tokens.len() + stream.blocks.len());
        for b in &stream.blocks {
            if let Coding::Stored { len, .. } = b.coding {
                packed.push(STORED | u32::from(len));
            } else {
                packed.extend(stream.tokens.get(b.tokens.clone())?.iter().map(|&t| pack(t)));
            }
        }
        Self::from_packed(&stream.plain, packed)
    }

    /// The base stream of plain text `plain` and packed tokens `tokens`
    /// (`inflate::inflate_packed`), if they make that text's length and it is not too large
    /// to follow.
    #[must_use]
    #[allow(clippy::disallowed_methods)] // a table of 2^bits (bits 24 at most) and one start a 64 tokens of a stream held
    pub fn from_packed(plain: &'a [u8], tokens: Vec<u32>) -> Option<Self> {
        if plain.len() as u64 >= u64::from(u32::MAX) || tokens.len() as u64 >= u64::from(u32::MAX) {
            return None;
        }
        let bits = (tokens.len().min(1 << 23) * 2).next_power_of_two().trailing_zeros().clamp(10, 24);
        let mut base = Self { plain, tokens, starts: Vec::new(), table: vec![0; 1 << bits], bits };
        // Summed in 64 bits, and checked against the text before it is narrowed or hashed at: on
        // 32-bit targets tokens past the text could wrap to its length, or hash past the end of
        // the address space. Tokens that pass the text do not make it.
        let mut pos = 0u64;
        for j in 0..base.tokens.len() {
            if pos > plain.len() as u64 {
                return None;
            }
            #[allow(clippy::cast_possible_truncation)]
            if j % 64 == 0 {
                base.starts.push(pos as u32);
            }
            let v = base.tokens[j];
            #[allow(clippy::cast_possible_truncation)] // within the text (checked above)
            if v & STORED == 0
                && let Some(h) = base.key(plain, pos as usize)
            {
                #[allow(clippy::cast_possible_truncation)]
                {
                    base.table[h] = j as u32 + 1;
                }
            }
            pos += packed_len(v) as u64;
        }
        (pos == plain.len() as u64).then_some(base)
    }

    fn key(&self, plain: &[u8], at: usize) -> Option<usize> {
        let bytes = plain.get(at.checked_sub(SAME_BEFORE)?..at + SAME_AFTER)?;
        let a = u64::from_le_bytes(bytes[SAME_BEFORE - KEY_BEFORE..SAME_BEFORE].try_into().ok()?);
        let b = u64::from_le_bytes(bytes[SAME_BEFORE..SAME_BEFORE + KEY_AFTER].try_into().ok()?);
        let h = a.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ b.wrapping_mul(0xc2b2_ae3d_27d4_eb4f).rotate_left(29);
        #[allow(clippy::cast_possible_truncation)]
        Some((h.wrapping_mul(0x1656_67b1_9e37_79f9) >> (64 - self.bits)) as usize)
    }

    /// Where token `j` starts in the plain text.
    fn start(&self, j: usize) -> usize {
        let first = j / 64 * 64;
        self.starts[j / 64] as usize + self.tokens[first..j].iter().map(|&v| packed_len(v)).sum::<usize>()
    }

    /// Token `j` (none for a stored block).
    fn token(&self, j: usize) -> Option<Token> {
        let v = self.tokens[j];
        #[allow(clippy::cast_possible_truncation)]
        if v & COPY != 0 {
            Some(Token::Copy { len: ((v >> 16) & 0x1ff) as u16, dist: v as u16 })
        } else if v & STORED != 0 {
            None
        } else {
            Some(Token::Literal(v as u8))
        }
    }

    /// The base's token whose start has the bytes around `pos` of `plain`, and where it
    /// starts.
    fn find(&self, plain: &[u8], pos: usize) -> Option<(usize, usize)> {
        let j = (self.table[self.key(plain, pos)?] as usize).checked_sub(1)?;
        let q = self.start(j);
        (self.plain.get(q - SAME_BEFORE..q + SAME_AFTER)? == &plain[pos - SAME_BEFORE..pos + SAME_AFTER]).then_some((j, q))
    }
}

/// The guesses from a base stream: where the bytes around a position are those around the
/// start of one of its tokens, that token, and while the tokens are the base's, the base's
/// next tokens. Guesses are taken only where the stream is likely to have the base's token:
/// a copy from where it has been the base's since (it could have had other matches), a
/// literal once it has been for long; following `STRICT`ly, a copy only of the predictor's
/// nice length or once the whole window is the base's.
struct Follower<'b, 'a> {
    base: Option<&'b Base<'a>>,
    /// The base token at the last position, if it fits there.
    last: Option<(usize, Token)>,
    /// Where the stream has been the base's from (while it is).
    since: usize,
    strict: bool,
    /// Tokens whose base token fit but was not taken: literals, copies (research).
    untrusted: [usize; 2],
}

/// Ways of following a base stream ([`Follower`]).
const LOOSE: u8 = 0;
const STRICT: u8 = 1;

/// Bytes of the base the stream has to have had before a literal of the base is guessed
/// (following loosely).
const LITERAL_SINCE: usize = 4096;

impl<'b, 'a> Follower<'b, 'a> {
    const fn new(base: Option<&'b Base<'a>>, way: u8) -> Self {
        Self { base, last: None, since: 0, strict: way == STRICT, untrusted: [0; 2] }
    }

    /// The base's guess at the token at `pos` of `plain`, if it has one that fits there.
    #[inline]
    fn guess(&mut self, plain: &[u8], pos: usize, pr: &Predictor<'_>) -> Option<Token> {
        let base = self.base?;
        let next = self.last.take().map(|(j, _)| j + 1).filter(|&j| j < base.tokens.len());
        let j = if let Some(j) = next {
            j
        } else {
            let (j, q) = base.find(plain, pos)?;
            // The text has been the base's (at this offset) from as far back as they agree,
            // within a window.
            let reach = (WINDOW + MAX_MATCH).min(q).min(pos);
            self.since = pos - common_suffix(&plain[pos - reach..pos], &base.plain[q - reach..q]);
            j
        };
        // (Following stops at a stored block.)
        let t = base.token(j)?;
        let (fits, trusted) = match t {
            Token::Literal(b) => (plain.get(pos) == Some(&b), pos - self.since >= if self.strict { WINDOW } else { LITERAL_SINCE }),
            Token::Copy { len, dist } => {
                let (len, dist) = (usize::from(len), usize::from(dist));
                let fits = dist <= pos && len <= plain.len() - pos && pr.length_at(pos, dist) >= len;
                (fits, dist <= pos - self.since && (!self.strict || len >= pr.nice || pos - self.since >= WINDOW))
            }
        };
        if !fits {
            return None;
        }
        self.last = Some((j, t));
        if !trusted {
            self.untrusted[usize::from(matches!(t, Token::Copy { .. }))] += 1;
        }
        trusted.then_some(t)
    }

    /// After the token `actual`: the base followed on only if it is the base's.
    #[inline]
    fn after(&mut self, actual: Token) {
        if self.last.is_some_and(|(_, t)| t != actual) {
            self.last = None;
        }
    }
}

const fn as_guess(t: Token) -> Option<(usize, usize)> {
    match t {
        Token::Literal(_) => None,
        Token::Copy { len, dist } => Some((len as usize, dist as usize)),
    }
}

/// The make-up of the corrections of `stream` (research builds: `--cfg ndelta_research`).
#[cfg(ndelta_research)]
#[must_use]
pub fn stats(stream: &Stream) -> Stats {
    let best = Params { miniz_trees: miniz_trees(stream), ..choose(stream, &|_| true, FULL_TRY_MAX)[0] };
    let mut st = Stats { settings: alloc::format!("{best:?}"), ..Stats::default() };
    encode_inner(stream, best, &mut st);
    st
}

/// A wrong guess: the token's index, the guess, the token, whether the guessed distance
/// was offered, the distance's place among the chain's other candidates and their count.
struct Wrong {
    index: usize,
    guess: Option<(usize, usize)>,
    actual: Option<(usize, usize)>,
    try_guess: bool,
    hop: usize,
    candidates: usize,
}

/// The predictor's wrong guesses over `stream`'s tokens (only the first `cap + 1` of them:
/// trials stop once they cannot rank), over the plain ranges `sample` only (if given), and
/// each token's guess context (`why`); `None` where they cannot be held (on 32-bit targets
/// 34 M of them, 40 bytes each, doubled past what a `Vec` holds and panicked on full trials,
/// whose `cap` is any; C20 sweep N10).
#[allow(clippy::disallowed_methods)] // encoder: the wrong guesses within `cap`, room made fallibly at capacity (C21, N10); a position's candidates, `2 * HOPS` at most
fn guesses_in(stream: &Stream, p: Params, cap: usize, base: Option<(&Base<'_>, u8)>, st: &mut Stats, why: Option<&mut Vec<u8>>) -> Option<Vec<Wrong>> {
    let mut why_out = why;
    let mut pr = Predictor::new(&stream.plain, p);
    let mut follower = Follower::new(base.map(|b| b.0), base.map_or(LOOSE, |b| b.1));
    let mut out = Vec::new();
    let mut pos = 0;
    let mut index = 0;
    for b in &stream.blocks {
        if let Coding::Stored { len, .. } = b.coding {
            pos += usize::from(len);
            continue;
        }
        for &t in &stream.tokens[b.tokens.clone()] {
            let from_base = follower.guess(&stream.plain, pos, &pr);
            let (guess, context) = match from_base {
                Some(g) => (as_guess(g), FOLLOWED),
                None => (pr.predict(pos), pr.why),
            };
            follower.after(t);
            if from_base.is_some() {
                st.followed += 1;
                st.followed_wrong += usize::from(from_base != Some(t));
            }
            if let Some(w) = why_out.as_mut() {
                #[allow(clippy::cast_possible_truncation)]
                w.push(context as u8);
            }
            let actual = match t {
                Token::Literal(_) => None,
                Token::Copy { len, dist } => Some((usize::from(len), usize::from(dist))),
            };
            st.tokens += 1;
            if guess != actual {
                let mut w = Wrong { index, guess, actual, try_guess: false, hop: 0, candidates: 0 };
                match (guess, actual) {
                    (None, Some(_)) => st.match_for_lit += 1,
                    (Some(_), None) => st.lit_for_match += 1,
                    (Some((gl, gd)), Some((al, ad))) => {
                        st.other_len += usize::from(gl != al);
                        st.other_dist += usize::from(gd != ad);
                    }
                    _ => {}
                }
                if let Some((len, dist)) = actual {
                    let gdist = guess.map_or(0, |g| g.1);
                    w.try_guess = guess.is_some() && gdist <= pos && pr.length_at(pos, gdist) >= len;
                    if !w.try_guess || dist != gdist {
                        let cands = pr.candidates(pos, len, if w.try_guess { gdist } else { 0 });
                        w.candidates = cands.len();
                        w.hop = cands.iter().position(|&d| d == dist).unwrap_or(cands.len());
                        st.off_chain += usize::from(w.hop == cands.len());
                    }
                }
                if out.len() == out.capacity() {
                    #[cfg(test)]
                    if crate::faults::due() {
                        return None;
                    }
                    out.try_reserve(1).ok()?;
                }
                out.push(w);
                if out.len() > cap {
                    return Some(out);
                }
            }
            let len = token_len(t);
            pr.advance(pos, len);
            pos += len;
            index += 1;
        }
    }
    st.untrusted = follower.untrusted;
    Some(out)
}


fn encode_count(e: &mut Encoder, m: &mut Model, count: usize) {
    #[allow(clippy::cast_possible_truncation)]
    let tz = if count == 0 { 0 } else { count.trailing_zeros().min(31) };
    m.count_zeros.encode(e, tz);
    #[allow(clippy::cast_possible_truncation)]
    m.count.encode(e, (count >> tz) as u32);
}

/// A count [`encode_count`] wrote; past the address space, `usize::MAX` (refused by every caller):
/// shifted as a `usize`, a count's high bits were lost on 32-bit targets, where a count a 64-bit
/// decoder refuses read as a small one (C21 sweep).
fn decode_count(d: &mut Decoder<'_>, m: &mut Model) -> usize {
    let tz = m.count_zeros.decode(d);
    u64::from(m.count.decode(d)).checked_shl(tz).and_then(|c| usize::try_from(c).ok()).unwrap_or(usize::MAX)
}

/// Codes the tokens of `stream` (inflated with its tokens) against the predictor: the
/// smaller of the two ways to say which guesses are wrong (runs, or a flag per token in the
/// context of the guess), and which it is (flags).
#[cfg(ndelta_research)]
fn encode_inner(stream: &Stream, p: Params, st: &mut Stats) -> (bool, Vec<u8>) {
    encode_capped(stream, p, usize::MAX, None, st).map(|e| (e.1, e.2)).unwrap_or_default()
}

/// As `encode_inner`, with the count of wrong guesses, unless there are more than `cap`;
/// guessing from `base` where it can.
fn encode_capped(stream: &Stream, p: Params, cap: usize, base: Option<(&Base<'_>, u8)>, st: &mut Stats) -> Option<(usize, bool, Vec<u8>)> {
    let mut why = Vec::new();
    let wrongs = guesses_in(stream, p, cap, base, st, Some(&mut why))?;
    if wrongs.len() > cap {
        return None;
    }
    let mut best: Option<(bool, Vec<u8>)> = None;
    for flags in [false, true] {
        let mut stats = st.clone();
        let out = code(stream, &wrongs, &why, flags, p.miniz_trees, &mut stats);
        if best.as_ref().is_none_or(|b| out.len() < b.1.len()) {
            best = Some((flags, out));
            *st = stats;
        }
    }
    best.map(|(flags, out)| (wrongs.len(), flags, out))
}

/// [`encode_inner`]'s coding one way.
fn code(stream: &Stream, wrongs: &[Wrong], why: &[u8], flags: bool, miniz_trees: bool, st: &mut Stats) -> Vec<u8> {
    let mut e = Encoder::new();
    let mut prev_ok = 1usize;
    let mut m = Model::new();
    let mut trees = Trees::new(miniz_trees);
    let (mut prev_kind, mut prev_count, mut prev_stored) = (3usize, 0usize, 0usize);
    let mut next_wrong = wrongs.iter().peekable();
    let mut left: Option<usize> = None;
    let mut index = 0usize;
    for b in &stream.blocks {
        let kind = kind_of(&b.coding);
        let c_block = e.cost;
        st.blocks += 1;
        m.kind[prev_kind].encode(&mut e, kind);
        e.bit(&mut m.last[kind as usize], b.last);
        prev_kind = kind as usize;
        if let Coding::Stored { padding, len } = b.coding {
            let same = usize::from(len) == prev_stored;
            e.bit(&mut m.same_stored, same);
            if !same {
                e.direct(u32::from(len), 16);
            }
            prev_stored = usize::from(len);
            m.padding.encode(&mut e, u32::from(padding));
            st.cost[2] += e.cost - c_block;
            continue;
        }
        let tokens = &stream.tokens[b.tokens.clone()];
        let same = tokens.len() == prev_count;
        e.bit(&mut m.same_count[kind as usize], same);
        if !same {
            encode_count(&mut e, &mut m, tokens.len());
        }
        prev_count = tokens.len();
        let c0 = e.cost;
        st.cost[2] += c0 - c_block;
        for _ in tokens {
            if flags {
                let ok = next_wrong.peek().is_none_or(|w| w.index != index);
                let c = e.cost;
                e.bit(&mut m.right[usize::from(why[index])][prev_ok], ok);
                st.cost[0] += e.cost - c;
                prev_ok = usize::from(ok);
                if !ok {
                    let w = next_wrong.next().unwrap_or_else(|| unreachable!());
                    let c = e.cost;
                    encode_wrong(&mut e, &mut m, w);
                    st.cost[1] += e.cost - c;
                }
                index += 1;
                continue;
            }
            if left.is_none() {
                let run = next_wrong.peek().map_or(stream.tokens.len(), |w| w.index) - index;
                let c = e.cost;
                #[allow(clippy::cast_possible_truncation)]
                m.run_length.encode(&mut e, run as u32);
                st.cost[0] += e.cost - c;
                left = Some(run);
            }
            if left == Some(0) {
                let w = next_wrong.next().unwrap_or_else(|| unreachable!());
                let c = e.cost;
                encode_wrong(&mut e, &mut m, w);
                st.cost[1] += e.cost - c;
                left = None;
            } else {
                left = left.map(|l| l - 1);
            }
            index += 1;
        }
        if let Coding::Dynamic(h) = &b.coding {
            let c = e.cost;
            let (same, same_codes) = encode_header(&mut e, &mut m, &mut trees, h, tokens);
            st.cost[3] += e.cost - c;
            st.other_headers += usize::from(!same);
            st.other_lengths += usize::from(!same_codes);
        }
    }
    m.tail.encode(&mut e, u32::from(stream.tail_bits));
    for c in &mut st.cost {
        *c /= 8.0;
    }
    e.finish()
}

fn encode_wrong(e: &mut Encoder, m: &mut Model, w: &Wrong) {
    let g = usize::from(w.guess.is_some());
    if w.guess.is_some() {
        e.bit(&mut m.is_literal[guess_kind(w.guess) - 1], w.actual.is_none());
    }
    let Some((len, dist)) = w.actual else { return };
    let (glen, gdist) = w.guess.unwrap_or((0, 0));
    if w.guess.is_some() {
        e.bit(&mut m.same_len[0], len == glen);
    }
    if w.guess.is_none() || len != glen {
        #[allow(clippy::cast_possible_truncation)]
        m.len[g].encode(e, (len - MIN_MATCH) as u32);
    }
    if w.try_guess {
        e.bit(&mut m.same_dist[0], dist == gdist);
    }
    if !w.try_guess || dist != gdist {
        #[allow(clippy::cast_possible_truncation)]
        m.hop[g].encode(e, w.hop as u32);
        if w.hop == w.candidates {
            #[allow(clippy::cast_possible_truncation)]
            e.direct((dist - 1) as u32, 15);
        }
    }
}

/// How the encoder builds a dynamic block's codes, which the corrections guess: as zlib
/// does, or as miniz does (`tdefl_start_dynamic_block`).
struct Trees {
    blocks: Blocks,
    miniz: bool,
}

impl Trees {
    fn new(miniz: bool) -> Self {
        Self { blocks: Blocks::new(2, false, false), miniz }
    }

    /// The code lengths for symbol frequencies (the end of block counted): literal/length
    /// and distance codes, as many as the header names.
    fn lengths(&mut self, lit: &[u32], dist: &[u32]) -> (Vec<u8>, Vec<u8>) {
        if !self.miniz {
            return self.blocks.zlib_lengths(lit, dist);
        }
        let (mut l, mut d) = (miniz_lengths(lit, 15), miniz_lengths(dist, 15));
        let lit_codes = (258..=286).rev().find(|&n| l[n - 1] != 0).unwrap_or(257);
        let dist_codes = (2..=30).rev().find(|&n| d[n - 1] != 0).unwrap_or(1);
        l.truncate(lit_codes);
        d.truncate(dist_codes);
        (l, d)
    }

    /// The code-length symbols (with their repeat bits) for the lengths.
    fn runs(&self, lit: &[u8], dist: &[u8]) -> Vec<(u8, u8)> {
        if self.miniz { miniz_runs(lit, dist) } else { Blocks::zlib_runs(lit, dist) }
    }

    /// The code-length code's lengths for code-length symbols, and how many it sends.
    fn cl_lengths(&mut self, syms: &[(u8, u8)]) -> ([u8; 19], usize) {
        if !self.miniz {
            return self.blocks.zlib_cl_lengths(syms);
        }
        let mut freq = [0u32; 19];
        for &(sym, _) in syms {
            freq[usize::from(sym).min(18)] += 1;
        }
        let lengths = miniz_lengths(&freq, 7);
        let mut out = [0u8; 19];
        out.copy_from_slice(&lengths[..19]);
        let last = (0..19).rev().find(|&k| out[CL_ORDER[k]] != 0).map_or(0, |k| k + 1);
        (out, last.max(4))
    }
}

/// miniz's code lengths, at most `limit` long, for the frequencies `freq` (kept in 16 bits,
/// as miniz keeps them): its sort by frequency (stable), its minimum-redundancy lengths
/// (Moffat and Katajainen's in-place method), its limiting of the lengths.
#[allow(clippy::disallowed_methods)] // one tree's code lengths and runs: 316 entries at most
fn miniz_lengths(freq: &[u32], limit: usize) -> Vec<u8> {
    // Stable by frequency: the indices (below 2^16, alphabets are) are distinct and ascending,
    // so frequency then index orders as a stable sort would (an unstable sort of one `usize`
    // per symbol is less code: the decoder sorts `usize`s elsewhere).
    #[allow(clippy::cast_possible_truncation)]
    let mut keys: Vec<usize> =
        freq.iter().enumerate().map(|(i, &f)| usize::from(f as u16) << 16 | i).filter(|&k| k >> 16 != 0).collect();
    keys.sort_unstable();
    #[allow(clippy::cast_possible_truncation)]
    let mut syms: Vec<(u16, usize)> = keys.into_iter().map(|k| ((k >> 16) as u16, k & 0xffff)).collect();
    let n = syms.len();
    let mut out = vec![0u8; freq.len()];
    if n == 0 {
        return out;
    }
    // Moffat and Katajainen's in-place minimum-redundancy code lengths (keys wrap at 16 bits).
    let a = &mut syms;
    if n == 1 {
        a[0].0 = 1;
    } else {
        a[0].0 = a[0].0.wrapping_add(a[1].0);
        let (mut root, mut leaf) = (0usize, 2usize);
        for next in 1..n - 1 {
            #[allow(clippy::cast_possible_truncation)]
            if leaf >= n || a[root].0 < a[leaf].0 {
                a[next].0 = a[root].0;
                a[root].0 = next as u16;
                root += 1;
            } else {
                a[next].0 = a[leaf].0;
                leaf += 1;
            }
            #[allow(clippy::cast_possible_truncation)]
            if leaf >= n || (root < next && a[root].0 < a[leaf].0) {
                a[next].0 = a[next].0.wrapping_add(a[root].0);
                a[root].0 = next as u16;
                root += 1;
            } else {
                a[next].0 = a[next].0.wrapping_add(a[leaf].0);
                leaf += 1;
            }
        }
        a[n - 2].0 = 0;
        for next in (0..n.saturating_sub(2)).rev() {
            a[next].0 = a[usize::from(a[next].0)].0 + 1;
        }
        // (`root` and `next` one past the entries miniz's indices name.)
        let (mut avbl, mut used, mut depth) = (1usize, 0usize, 0u16);
        let (mut root, mut next) = (n - 1, n);
        while avbl > 0 {
            while root > 0 && a[root - 1].0 == depth {
                used += 1;
                root -= 1;
            }
            while avbl > used {
                next -= 1;
                a[next].0 = depth;
                avbl -= 1;
            }
            avbl = 2 * used;
            depth += 1;
            used = 0;
        }
    }
    // Lengths limited as miniz limits them (`tdefl_huffman_enforce_max_code_size`).
    let mut count = [0usize; 33];
    for s in a.iter() {
        count[usize::from(s.0).min(32)] += 1;
    }
    if n > 1 {
        for i in limit + 1..=32 {
            count[limit] += count[i];
            count[i] = 0;
        }
        let mut total: u64 = (1..=limit).map(|i| (count[i] as u64) << (limit - i)).sum();
        // (A complete code has some at the limit while it is over; damaged data may not.)
        while total != 1 << limit && count[limit] != 0 {
            count[limit] -= 1;
            for i in (1..limit).rev() {
                if count[i] != 0 {
                    count[i] -= 1;
                    count[i + 1] += 2;
                    break;
                }
            }
            total -= 1;
        }
    }
    // The shortest lengths to the most frequent symbols.
    let mut j = n;
    for (len, &c) in count.iter().enumerate().take(limit + 1).skip(1) {
        for _ in 0..c {
            j -= 1;
            #[allow(clippy::cast_possible_truncation)]
            {
                out[a[j].1] = len as u8;
            }
        }
    }
    out
}

/// miniz's code-length symbols for the lengths of both codes (packed together, runs of a
/// length after it is sent once, of up to 6; runs of zeros of up to 138).
#[allow(clippy::disallowed_methods)] // one tree's code lengths and runs: 316 entries at most
fn miniz_runs(lit: &[u8], dist: &[u8]) -> Vec<(u8, u8)> {
    let mut out = Vec::new();
    let (mut zeros, mut repeats, mut prev) = (0u8, 0u8, 0xffu8);
    let flush_repeats = |out: &mut Vec<(u8, u8)>, repeats: &mut u8, prev: u8| {
        if *repeats != 0 {
            if *repeats < 3 {
                out.extend(core::iter::repeat_n((prev, 0), usize::from(*repeats)));
            } else {
                out.push((16, *repeats - 3));
            }
            *repeats = 0;
        }
    };
    let flush_zeros = |out: &mut Vec<(u8, u8)>, zeros: &mut u8| {
        if *zeros != 0 {
            if *zeros < 3 {
                out.extend(core::iter::repeat_n((0, 0), usize::from(*zeros)));
            } else if *zeros <= 10 {
                out.push((17, *zeros - 3));
            } else {
                out.push((18, *zeros - 11));
            }
            *zeros = 0;
        }
    };
    for &size in lit.iter().chain(dist) {
        if size == 0 {
            flush_repeats(&mut out, &mut repeats, prev);
            zeros += 1;
            if zeros == 138 {
                flush_zeros(&mut out, &mut zeros);
            }
        } else {
            flush_zeros(&mut out, &mut zeros);
            if size == prev {
                repeats += 1;
                if repeats == 6 {
                    flush_repeats(&mut out, &mut repeats, prev);
                }
            } else {
                flush_repeats(&mut out, &mut repeats, prev);
                out.push((size, 0));
            }
        }
        prev = size;
    }
    if repeats != 0 {
        flush_repeats(&mut out, &mut repeats, prev);
    } else {
        flush_zeros(&mut out, &mut zeros);
    }
    out
}

fn encode_header(e: &mut Encoder, m: &mut Model, trees: &mut Trees, h: &Header, tokens: &[Token]) -> (bool, bool) {
    let (lf, df) = frequencies(tokens);
    let (pl, pd) = trees.lengths(&lf, &df);
    let lit = usize::from(h.lit_codes);
    let (al, ad) = h.lengths.split_at(lit);
    let runs = trees.runs(al, ad);
    let (cl, cl_codes) = trees.cl_lengths(&h.cl_symbols);
    let same = al == pl.as_slice()
        && ad == pd.as_slice()
        && h.cl_symbols == runs
        && h.cl_lengths == cl
        && usize::from(h.cl_codes) == cl_codes;
    e.bit(&mut m.same_header, same);
    if same {
        return (true, true);
    }
    let same_codes = al == pl.as_slice() && ad == pd.as_slice();
    e.bit(&mut m.same_codes, same_codes);
    if !same_codes {
        e.direct(u32::from(h.lit_codes) - 257, 5);
        e.direct(u32::from(h.dist_codes) - 1, 5);
        for (i, &l) in al.iter().enumerate() {
            let ctx = pl.get(i).map_or(16, |&x| usize::from(x));
            m.lengths[ctx].encode(e, u32::from(l));
        }
        for (i, &l) in ad.iter().enumerate() {
            let ctx = pd.get(i).map_or(16, |&x| usize::from(x));
            m.lengths[ctx].encode(e, u32::from(l));
        }
    }
    let same_runs = h.cl_symbols == runs;
    e.bit(&mut m.same_runs, same_runs);
    if !same_runs {
        for &(sym, extra) in &h.cl_symbols {
            m.run.encode(e, u32::from(sym));
            match sym {
                16 => e.direct(u32::from(extra), 2),
                17 => e.direct(u32::from(extra), 3),
                18 => e.direct(u32::from(extra), 7),
                _ => {}
            }
        }
    }
    let same_cl = h.cl_lengths == cl && usize::from(h.cl_codes) == cl_codes;
    e.bit(&mut m.same_cl, same_cl);
    if !same_cl {
        e.direct(u32::from(h.cl_codes) - 4, 4);
        for &k in &CL_ORDER[..usize::from(h.cl_codes)] {
            e.direct(u32::from(h.cl_lengths[k]), 3);
        }
    }
    (false, same_codes)
}

/// The predictor's settings with the fewest wrong guesses over the first `TRIAL` plain
/// bytes: the level (with three- or four-byte hashes), then the hash size, then the filters.
#[allow(clippy::too_many_lines)]
/// None where, after the first ranking, `pays` says corrections of an estimated size (from
/// the best's wrong guesses on the short stretches) would not pay.
#[allow(clippy::disallowed_methods)] // encoder: one choice a setting tried, a few
fn choose(stream: &Stream, pays: &dyn Fn(usize) -> bool, full_try_max: usize) -> Vec<Params> {
    // Stretches spread over the text (a stream can change its ways after its start): short
    // ones to rank the settings, longer ones to pick among the best few.
    let n = stream.plain.len();
    // Where every 64th token starts: a stretch of long matches is made longer (up to
    // `STRETCH_GROWTH` times) to hold a quarter as many tokens as bytes.
    let mut sparse = Vec::new();
    let (mut pos, mut index) = (0usize, 0usize);
    for b in &stream.blocks {
        if let Coding::Stored { len, .. } = b.coding {
            pos += usize::from(len);
            continue;
        }
        for &t in &stream.tokens[b.tokens.clone()] {
            if index % 64 == 0 {
                sparse.push(pos);
            }
            pos += token_len(t);
            index += 1;
        }
    }
    let stretches = |piece: usize, growth: usize| -> Vec<(usize, usize)> {
        let piece = piece.min(n / 4).max(1);
        [0, n / 3, 2 * n / 3, n - n / 10]
            .iter()
            .map(|&at| {
                let first = sparse.partition_point(|&p| p < at);
                let tokens_end = sparse.get(first + piece / 4 / 64).copied().unwrap_or(n);
                (at, tokens_end.min(at + growth * piece).max(at + piece).min(n))
            })
            .collect()
    };
    let (short, long) = (stretches(TRIAL / 32, STRETCH_GROWTH), stretches(TRIAL / 4, 1));
    let starts = token_starts(stream);
    let wrong = |p: Params, ranges: &[(usize, usize)], cap: usize| sampled_guesses(stream, p, cap, ranges, &starts).len();
    let far = stream.tokens.iter().map(|t| if let Token::Copy { dist, .. } = *t { usize::from(dist) } else { 0 }).max().unwrap_or(0);
    let window_bits = (9..16u8).find(|&w| (1usize << w) - (MAX_MATCH + MIN_MATCH + 1) >= far).unwrap_or(16);
    let mut ranked: Vec<(usize, Params)> = Vec::new();
    // Only the best `RANKED` on the short stretches go on: a trial stops once it is worse
    // than that many already.
    let rank = |p: Params, ranked: &mut Vec<(usize, Params)>| {
        if !p.valid() {
            return;
        }
        let w = wrong(p, &short, kth_best(ranked, RANKED));
        if crate::research_switch("NDCHOOSE") {
            research_print!("{p:?}: {w}");
        }
        ranked.push((w, p));
    };
    for four in [false, true] {
        for level in [9u8, 6, 8, 7, 5, 4, 1, 2, 3] {
            rank(Params::level(level, 15, !four, false, four, window_bits), &mut ranked);
        }
    }
    for level in [1u8, 2, 3, 4, 6, 9] {
        rank(Params { miniz: true, ..Params::level(level, 12, true, false, false, window_bits) }, &mut ranked);
    }
    // miniz's fastest level: one probe of a table of 4096 three-byte hashes.
    let p = Params::level(1, 12, true, false, false, 16);
    rank(Params { good: 258, lazy: 2, nice: 258, chain: 1, miniz: true, mfast: true, ..p }, &mut ranked);
    // Greedy encoders that take the first match of the chain or the next few (as one-probe
    // hash tables do), every string inserted.
    for four in [false, true] {
        for chain in [1u16, 2, 4] {
            let p = Params::level(1, 15, !four, false, four, window_bits);
            rank(Params { good: 258, lazy: 258, nice: 258, chain, ..p }, &mut ranked);
        }
    }
    // miniz's normal levels: lazy matching up to 128, 32 as zlib's good, no nice length,
    // three-byte matches dropped from 8 KiB, probes (about a chain step each) by level.
    for (chain, slow) in [(16u16, true), (32, true), (128, true), (256, true), (512, true), (768, true), (1500, true), (6, false), (32, false)] {
        let p = Params::level(9, 15, true, false, false, window_bits);
        let lazy = if slow { 128 } else { 258 };
        rank(Params { good: 32, lazy, nice: 258, chain, slow, far_8k: true, probes: true, ..p }, &mut ranked);
    }
    sort_by_first(&mut ranked);
    let short_tokens = tokens_within(stream, &short);
    // In 64 bits (32-bit targets overflowed: a wrong guess count times the tokens).
    let estimate = ranked[0].0 as u64 * stream.tokens.len() as u64 / short_tokens.max(1) as u64 * EST_BYTES_PER_WRONG.0 as u64 / EST_BYTES_PER_WRONG.1 as u64;
    if !pays(usize::try_from(estimate).unwrap_or(usize::MAX)) {
        return Vec::new();
    }
    let base = ranked[0].1;
    for hash_bits in 8..=16 {
        for filtered in [false, true] {
            if (hash_bits != 15 || filtered) && (!filtered || base.slow) {
                rank(Params { hash_bits, filtered, ..base }, &mut ranked);
            }
        }
    }
    if base.slow {
        rank(Params { too_far: !base.too_far, ..base }, &mut ranked);
        rank(Params { far_8k: !base.far_8k, ..base }, &mut ranked);
    }
    if base.window_bits < 15 {
        rank(Params { window_bits: 15, ..base }, &mut ranked);
    }
    // Either window when matches reach the end of zlib's: some encoders that go that far
    // do so rarely.
    if base.window_bits >= 15 {
        rank(Params { window_bits: 31 - base.window_bits, ..base }, &mut ranked);
    }
    sort_by_first(&mut ranked);
    let untuned: Vec<Params> = ranked.iter().take(2).map(|r| r.1).collect();
    // The table's lengths and chain set free, one at a time while that helps.
    let (mut score, mut cur) = ranked[0];
    for _ in 0..3 {
        let mut better = false;
        let c = cur;
        let half = |v: u16| (v / 2).max(1);
        let twice = |v: u16, cap: u16| v.saturating_mul(2).min(cap);
        let tries = [
            Params { chain: half(c.chain), ..c },
            Params { chain: twice(c.chain, MAX_CHAIN), ..c },
            Params { chain: (c.chain / 4).max(1), ..c },
            Params { chain: c.chain.saturating_mul(4).min(MAX_CHAIN), ..c },
            Params { nice: half(c.nice).max(3), ..c },
            Params { nice: twice(c.nice, 258), ..c },
            Params { nice: 258, ..c },
            Params { lazy: half(c.lazy), ..c },
            Params { lazy: twice(c.lazy, 258), ..c },
            Params { good: half(c.good), ..c },
            Params { good: twice(c.good, 258), ..c },
            Params { slow: !c.slow, ..c },
        ];
        for t in tries {
            if t == c || !t.valid() {
                continue;
            }
            let w = wrong(t, &short, kth_best(&ranked, RANKED));
            ranked.push((w, t));
            if w < score {
                (score, cur) = (w, t);
                better = true;
            }
        }
        if !better {
            break;
        }
    }
    sort_by_first(&mut ranked);
    // The best few on the short stretches, and the best before tuning (tuning can fit the
    // short stretches only), ranked on the long ones (a short stream's are all of it: they
    // are left to the full codings).
    let mut finalists: Vec<(usize, Params)> = Vec::new();
    let kept = if n <= full_try_max { FULL_TRIES } else { 1 };
    for p in ranked.iter().take(RANKED).map(|r| r.1).chain(untuned) {
        if !finalists.iter().any(|f| f.1 == p) {
            let w = if n <= SHORT_STREAM { 0 } else { wrong(p, &long, kth_best(&finalists, kept)) };
            finalists.push((w, p));
        }
    }
    sort_by_first(&mut finalists);
    #[cfg(ndelta_knobs)]
    if crate::research_switch("NDCHOOSE") {
        for f in &finalists {
            research_print!("final {:?}: {}", f.1, f.0);
        }
    }
    finalists.into_iter().map(|f| f.1).collect()
}

/// How much longer than its bytes a short stretch of long matches can be made (the long
/// ones gained nothing so).
const STRETCH_GROWTH: usize = 4;

/// Streams of at most this much plain text code all finalists in full (their long
/// stretches would be most of the stream).
const SHORT_STREAM: usize = 2 * TRIAL;

/// Bytes of corrections per wrong guess, at the least (as a fraction), for the early estimate.
const EST_BYTES_PER_WRONG: (usize, usize) = (3, 4);

/// How many tokens start within the plain `ranges`.
fn tokens_within(stream: &Stream, ranges: &[(usize, usize)]) -> usize {
    let (mut pos, mut count) = (0usize, 0usize);
    for b in &stream.blocks {
        if let Coding::Stored { len, .. } = b.coding {
            pos += usize::from(len);
            continue;
        }
        for &t in &stream.tokens[b.tokens.clone()] {
            count += usize::from(ranges.iter().any(|&(from, to)| pos >= from && pos < to));
            pos += token_len(t);
        }
    }
    count
}

/// Settings ranked on the short stretches that go on to the long ones (with the best two
/// before tuning).
const RANKED: usize = 4;

/// The `k`th smallest count of wrong guesses of `ranked` (none if there are fewer).
fn kth_best(ranked: &[(usize, Params)], k: usize) -> usize {
    if ranked.len() < k {
        return usize::MAX;
    }
    let mut scores: Vec<usize> = ranked.iter().map(|r| r.0).collect();
    *scores.select_nth_unstable(k - 1).1
}

/// The corrections that rebuild the raw deflate stream `raw` from its plain text, if the
/// stream is valid and they do (checked by rebuilding it). `limit` bounds the plain text.
#[must_use]
pub fn corrections(raw: &[u8], limit: usize) -> Option<Vec<u8>> {
    let stream = inflate_tokens(raw, limit).ok()?;
    if stream.consumed != raw.len() {
        return None;
    }
    corrections_inflated(&stream, raw)
}

/// As [`corrections`], for a stream already inflated with its tokens; `None` also for a stream
/// whose blocks and tokens are not as an inflate makes them (their fields are public).
#[must_use]
pub fn corrections_inflated(stream: &Stream, raw: &[u8]) -> Option<Vec<u8>> {
    corrections_reusing(stream, raw, None)
}

/// Whether `corrections` take tokens of a base stream (and [`rebuild_reusing`] needs them).
#[must_use]
pub fn reuses(corrections: &[u8]) -> bool {
    corrections.first() == Some(&VERSION_BASE)
}

/// As [`corrections_inflated`], guessing from `base` (a stream like this one) where that
/// does not make them more than a little larger: where the bytes around a position are those
/// around one of its tokens, that token and the ones after it, which cost no search for
/// matches. Such corrections need the same base to rebuild the stream ([`reuses`],
/// [`rebuild_reusing`]).
#[must_use]
pub fn corrections_reusing(stream: &Stream, raw: &[u8], base: Option<&Base<'_>>) -> Option<Vec<u8>> {
    corrections_if(stream, raw, base, &|_| true)
}

/// As [`corrections_reusing`], unless `pays` says corrections of about the size it is given
/// (estimated early, before most of the work) would not pay.
#[must_use]
pub fn corrections_if(stream: &Stream, raw: &[u8], base: Option<&Base<'_>>, pays: &dyn Fn(usize) -> bool) -> Option<Vec<u8>> {
    corrections_if_up_to(stream, raw, base, pays, FULL_TRY_MAX)
}

/// As [`corrections_if`], with the full trials (the best few settings coded in full, and loose
/// following of the base's stream) for streams of up to `full_try_max` bytes of plain text
/// rather than the default 8 MiB: each try takes a whole pass over the stream.
#[must_use]
#[allow(clippy::disallowed_methods)] // encoder: the corrections, no larger than the stream (checked), over a few trials
pub fn corrections_if_up_to(stream: &Stream, raw: &[u8], base: Option<&Base<'_>>, pays: &dyn Fn(usize) -> bool, full_try_max: usize) -> Option<Vec<u8>> {
    // The corrections code a copy's length, not its code: such a stream cannot come back,
    // and hash-chain positions are stored as `at as u32 + 1`.
    if stream.long_258 || stream.plain.len() as u64 >= u64::from(u32::MAX) || !crate::inflate::well_formed(stream) {
        return None;
    }
    let dbg = crate::research_switch("NDCHOOSE");
    let miniz_trees = miniz_trees(stream);
    let finalists: Vec<Params> = choose(stream, pays, full_try_max).into_iter().map(|p| Params { miniz_trees, ..p }).collect();
    // A short stream's finalists are all coded (the best `FULL_TRIES` so far in wrong
    // guesses going on to the end); a longer one's best few, each stopped at a quarter more
    // wrong guesses than the best's.
    let n = stream.plain.len();
    let short = n <= SHORT_STREAM;
    let tries = full_tries(n, full_try_max);
    let mut best: Option<(Vec<u8>, Params)> = None;
    let mut counts: Vec<(usize, Params)> = Vec::new();
    for p in finalists.into_iter().take(tries) {
        let cap = if short { kth_best(&counts, FULL_TRIES) } else { counts.first().map_or(usize::MAX, |c| c.0 + c.0 / 4 + 16) };
        let Some((wrongs, flags, body)) = encode_capped(stream, p, cap, None, &mut Stats::default()) else { continue };
        counts.push((wrongs, p));
        let mut out = vec![VERSION];
        p.write(&mut out, flags);
        out.extend_from_slice(&body);
        if dbg {
            research_print!("full {p:?}: {}", out.len());
        }
        if best.as_ref().is_none_or(|b| out.len() < b.0.len()) {
            best = Some((out, p));
        }
    }
    let (out, p) = best?;
    if let Some(base) = base.filter(|b| worth_following(stream, b)) {
        // Guesses from the base pay in decoding time: they are taken where they make the
        // corrections smaller, or where they are many and cost no more than a little. Strict
        // following is tried first; loose following too (the smaller taken) in streams up to
        // the full-trials bound (`FULL_TRY_MAX` by default) (in larger ones it was always worse).
        let most = out.len() + out.len() / FOLLOW_COST + 8;
        let mut chosen: Option<Vec<u8>> = None;
        for way in [STRICT, LOOSE] {
            let mut st = Stats::default();
            let Some((_, flags, body)) = encode_capped(stream, p, usize::MAX, Some((base, way)), &mut st) else { continue };
            let len = body.len() + 2 + p.width();
            if dbg {
                research_print!("following {way}: {len} (plain {}), followed {} wrong {} untrusted {:?}", out.len(), st.followed, st.followed_wrong, st.untrusted);
            }
            if (len < out.len() || (len <= most && st.followed * FOLLOWED_SHARE >= stream.tokens.len())) && chosen.as_ref().is_none_or(|c| len < c.len()) {
                let mut followed = vec![VERSION_BASE, way];
                p.write(&mut followed, flags);
                followed.extend_from_slice(&body);
                chosen = Some(followed);
            }
            if st.followed + st.untrusted[0] + st.untrusted[1] == 0 || n > full_try_max {
                break;
            }
        }
        if let Some(followed) = chosen
            && rebuild_reusing(&stream.plain, &followed, Some(base)).is_ok_and(|back| back == raw)
        {
            return Some(followed);
        }
    }
    (rebuild(&stream.plain, &out).ok()? == raw).then_some(out)
}

/// How many finalists a stream of `n` bytes of plain text has coded in full: all of a short
/// stream's, the best `FULL_TRIES` up to `full_try_max`, else the best.
const fn full_tries(n: usize, full_try_max: usize) -> usize {
    if n <= SHORT_STREAM {
        usize::MAX
    } else if n <= full_try_max {
        FULL_TRIES
    } else {
        1
    }
}

/// Whether more of the stream's dynamic blocks have the codes miniz builds than zlib's.
fn miniz_trees(stream: &Stream) -> bool {
    let (mut zlib, mut miniz) = (Trees::new(false), Trees::new(true));
    let mut score = 0i64;
    for b in &stream.blocks {
        if let Coding::Dynamic(h) = &b.coding {
            let (lf, df) = frequencies(&stream.tokens[b.tokens.clone()]);
            let same = |t: &mut Trees| {
                let (l, d) = t.lengths(&lf, &df);
                l.len() == usize::from(h.lit_codes) && l.iter().chain(&d).eq(h.lengths.iter())
            };
            score += i64::from(same(&mut miniz)) - i64::from(same(&mut zlib));
        }
    }
    score > 0
}

/// Whether `base` has the bytes around the starts of at least `1 / FOLLOWED_SHARE` of the
/// stream's tokens (every 16th looked at).
fn worth_following(stream: &Stream, base: &Base<'_>) -> bool {
    let (mut pos, mut index, mut looked, mut found) = (0, 0, 0, 0);
    for b in &stream.blocks {
        if let Coding::Stored { len, .. } = b.coding {
            pos += usize::from(len);
            continue;
        }
        for &t in &stream.tokens[b.tokens.clone()] {
            if index % 16 == 0 {
                looked += 1;
                found += usize::from(base.find(&stream.plain, pos).is_some());
            }
            pos += token_len(t);
            index += 1;
        }
    }
    found * FOLLOWED_SHARE >= looked && found > 0
}

/// Guesses from a base stream are taken if they make the corrections smaller, or at most
/// `1 / FOLLOW_COST` larger where they are at least `1 / FOLLOWED_SHARE` of the guesses.
const FOLLOW_COST: usize = 50;
const FOLLOWED_SHARE: usize = 8;

/// Canonical codes (bits reversed, as sent) of code `lengths`.
fn codes_of(lengths: &[u8]) -> Vec<u16> {
    let mut count = [0u32; 16];
    for &l in lengths {
        count[usize::from(l & 15)] += 1;
    }
    count[0] = 0;
    let mut next = [0u32; 16];
    let mut code = 0u32;
    for bits in 1..16 {
        code = (code + count[bits - 1]) << 1;
        next[bits] = code;
    }
    lengths
        .iter()
        .map(|&l| {
            let l = usize::from(l & 15);
            if l == 0 {
                return 0;
            }
            #[allow(clippy::cast_possible_truncation)]
            let c = reverse((next[l] & 0xffff) as u16, l);
            next[l] += 1;
            c
        })
        .collect()
}

/// Writes code `sym` of a code (lengths and reversed codes).
fn put_code(w: &mut BitWriter, codes: &[u16], lens: &[u8], sym: usize) -> Result<(), Error> {
    let (&c, &l) = codes.get(sym).zip(lens.get(sym)).ok_or(Error::Corrupt)?;
    if l == 0 {
        return Err(Error::Corrupt);
    }
    w.put(u32::from(c), u32::from(l));
    Ok(())
}

fn put_tokens(w: &mut BitWriter, tokens: &[Token], lcodes: &[u16], llens: &[u8], dcodes: &[u16], dlens: &[u8], max_out: usize) -> Result<(), Error> {
    for chunk in tokens.chunks(256) {
        // At most 6 bytes a token, and the bits held: a block's tokens may run to the plain
        // text's length, so the room is made per chunk, not per block ([`BitWriter::room`]).
        if !w.room(chunk.len() * 6 + 8) {
            return Err(Error::Limit);
        }
        for &t in chunk {
            match t {
                Token::Literal(b) => put_code(w, lcodes, llens, usize::from(b))?,
                Token::Copy { len, dist } => {
                    let l = (usize::from(len) - 3) % 256;
                    let code = usize::from(LENGTH_CODE[l]).min(28);
                    put_code(w, lcodes, llens, 257 + code)?;
                    let extra = u32::from(EXTRA_LBITS[code]);
                    if extra > 0 {
                        #[allow(clippy::cast_possible_truncation)]
                        w.put(l as u32 - u32::from(BASE_LENGTH[code]), extra);
                    }
                    let d = usize::from(dist) - 1;
                    let code = dist_code(d).min(29);
                    put_code(w, dcodes, dlens, code)?;
                    let extra = u32::from(EXTRA_DBITS[code]);
                    if extra > 0 {
                        #[allow(clippy::cast_possible_truncation)]
                        w.put(d as u32 - u32::from(BASE_DIST[code]), extra);
                    }
                }
            }
        }
        if w.out.len() > max_out {
            return Err(Error::Corrupt);
        }
    }
    put_code(w, lcodes, llens, 256)
}

/// Rebuilds the raw deflate stream from its plain text and `corrections`.
///
/// # Errors
/// [`Error::Corrupt`] if the corrections are not ones [`corrections`] wrote for this text,
/// [`Error::Limit`] if the stream cannot be held.
#[allow(clippy::too_many_lines, clippy::many_single_char_names)]
pub fn rebuild(plain: &[u8], corrections: &[u8]) -> Result<Vec<u8>, Error> {
    rebuild_reusing(plain, corrections, None)
}

/// As [`rebuild`], for corrections that may take tokens of the stream `base` (the tokens of
/// the base stream they were made with: [`corrections_reusing`]).
///
/// # Errors
/// [`Error::Corrupt`] if the corrections are not ones [`corrections_reusing`] wrote for this
/// text and base, [`Error::Limit`] if the stream cannot be held.
#[allow(clippy::too_many_lines, clippy::many_single_char_names)]
pub fn rebuild_reusing(plain: &[u8], corrections: &[u8], base: Option<&Base<'_>>) -> Result<Vec<u8>, Error> {
    rebuild_reusing_with(plain, corrections, base, usize::MAX, |n, f| (0..n).map(f).collect())
}

/// [`rebuild_reusing`] with the predictor's guesses made ahead in pieces of `piece` plain bytes
/// by `map(n, f)`, which must return `f(0)`, …, `f(n - 1)` in order (on any threads): each piece
/// follows its own guesses and notes them; the rebuild takes a noted guess wherever it reaches
/// the same position in the same lazy state (a guess depends on nothing else where every
/// position is in the chains: lazy matching's levels), and makes it itself elsewhere.
///
/// # Errors
/// As [`rebuild_reusing`].
#[allow(clippy::too_many_lines, clippy::many_single_char_names)]
pub fn rebuild_reusing_with<M>(plain: &[u8], corrections: &[u8], base: Option<&Base<'_>>, piece: usize, map: M) -> Result<Vec<u8>, Error>
where
    M: FnMut(usize, &(dyn Fn(usize) -> Vec<Ahead> + Sync)) -> Vec<Vec<Ahead>>,
{
    rebuild_reusing_bounded(plain, corrections, base, usize::MAX, piece, map)
}

/// As [`rebuild_reusing_with`], stopping with [`Error::Corrupt`] if the rebuilt stream exceeds
/// `max_out` bytes.
///
/// # Errors
/// As [`rebuild_reusing`], or [`Error::Corrupt`] if output exceeds `max_out`.
#[allow(clippy::too_many_lines, clippy::many_single_char_names)]
pub fn rebuild_reusing_bounded<M>(
    plain: &[u8],
    corrections: &[u8],
    base: Option<&Base<'_>>,
    max_out: usize,
    piece: usize,
    map: M,
) -> Result<Vec<u8>, Error>
where
    M: FnMut(usize, &(dyn Fn(usize) -> Vec<Ahead> + Sync)) -> Vec<Vec<Ahead>>,
{
    if plain.len() as u64 >= u64::from(u32::MAX) {
        return Err(Error::Corrupt);
    }
    let mut map = map;
    rebuild_inner(plain, corrections, base, max_out, piece, &mut map)
}

/// How [`rebuild_reusing_with`] runs the pieces' guesses.
type MapAhead<'m> = dyn FnMut(usize, &(dyn Fn(usize) -> Vec<Ahead> + Sync)) -> Vec<Vec<Ahead>> + 'm;

/// [`rebuild_reusing_with`], one copy for every `map` (code size).
#[inline(never)]
#[allow(clippy::too_many_lines, clippy::many_single_char_names)]
#[allow(clippy::disallowed_methods)] // within the rooms made first: `BitWriter::room` for a block's bytes, `try_reserve_exact(count)` for its tokens (C18 item 6)
fn rebuild_inner(
    plain: &[u8],
    corrections: &[u8],
    base: Option<&Base<'_>>,
    max_out: usize,
    piece: usize,
    map: &mut MapAhead<'_>,
) -> Result<Vec<u8>, Error> {
    let version = corrections.first().copied();
    if version != Some(VERSION) && (version != Some(VERSION_BASE) || base.is_none()) {
        return Err(Error::Corrupt);
    }
    let (way, at) = if version == Some(VERSION_BASE) { (*corrections.get(1).ok_or(Error::Corrupt)?, 2) } else { (LOOSE, 1) };
    if way > STRICT {
        return Err(Error::Corrupt);
    }
    let (p, flags, used) = Params::read(&corrections[at..]).ok_or(Error::Corrupt)?;
    let mut d = Decoder::new(&corrections[at + used..]);
    let mut prev_ok = 1usize;
    let mut m = Model::new();
    let mut follower = Follower::new(if version == Some(VERSION_BASE) { base } else { None }, way);
    let ahead: Vec<Ahead> = if p.slow && !p.mfast && plain.len() / 2 >= piece.max(1 << 16) && ahead_fits(plain.len()) {
        let n = plain.len().div_ceil(piece.max(1 << 16));
        let size = plain.len().div_ceil(n);
        map(n, &|k| guesses_ahead(plain, p, k * size..((k + 1) * size).min(plain.len()))).concat()
    } else {
        Vec::new()
    };
    let mut next_ahead = 0;
    let mut pr = Predictor::new(plain, p);
    let mut trees = Trees::new(p.miniz_trees);
    let mut w = BitWriter::default();
    let (mut prev_kind, mut prev_count, mut prev_stored) = (3usize, 0usize, 0usize);
    let mut left: Option<usize> = None;
    let mut pos = 0;
    let mut tokens = Vec::new();
    let mut count_blocks = 0usize;
    loop {
        count_blocks += 1;
        if count_blocks > plain.len() + (1 << 16) || d.overrun() {
            return Err(Error::Corrupt);
        }
        let kind = m.kind[prev_kind].decode(&mut d);
        if kind == 3 {
            return Err(Error::Corrupt);
        }
        let last = d.bit(&mut m.last[kind as usize]);
        prev_kind = kind as usize;
        // Room per block (its header here, the rest below once its size is known) where the
        // writes' own doubling would ask for more than a `Vec` holds: past 1 GiB on 32-bit
        // targets it panicked ("capacity overflow"; council round 13, Sol L1, Neon L3).
        if !w.room(4) {
            return Err(Error::Limit);
        }
        w.put(u32::from(last) | kind << 1, 3);
        if kind == 0 {
            let len = if d.bit(&mut m.same_stored) { prev_stored } else { d.direct(16) as usize };
            prev_stored = len;
            let padding = m.padding.decode(&mut d);
            let pad = (8 - w.bits_in_byte()) % 8;
            if pad < 32 && padding >> pad != 0 {
                return Err(Error::Corrupt);
            }
            #[allow(clippy::cast_possible_truncation)]
            w.put(padding, pad as u32);
            w.align();
            let bytes = plain.get(pos..pos + len).ok_or(Error::Corrupt)?;
            if w.out.len().saturating_add(4).saturating_add(len) > max_out {
                return Err(Error::Corrupt);
            }
            // The padding, the bits held, the sizes and the text.
            if !w.room(len + 10) {
                return Err(Error::Limit);
            }
            #[allow(clippy::cast_possible_truncation)]
            {
                w.out.extend_from_slice(&(len as u16).to_le_bytes());
                w.out.extend_from_slice(&(!(len as u16)).to_le_bytes());
            }
            w.out.extend_from_slice(bytes);
            pos += len;
        } else {
            let count = if d.bit(&mut m.same_count[kind as usize]) { prev_count } else { decode_count(&mut d, &mut m) };
            // Every deflate token emits at least one Huffman bit, so `count` tokens take at least
            // `count / 8` output bytes.
            if count > plain.len() - pos + 1 || count / 8 > max_out.saturating_sub(w.out.len()) {
                return Err(Error::Corrupt);
            }
            prev_count = count;
            if tokens.capacity() < count {
                tokens = Vec::new();
                tokens.try_reserve_exact(count).map_err(|_| Error::Limit)?;
            } else {
                tokens.clear();
            }
            for _ in 0..count {
                let from_base = follower.guess(plain, pos, &pr);
                let (guess, context) = match from_base {
                    Some(g) => (as_guess(g), FOLLOWED),
                    None => (pr.predict_or_take(pos, &ahead, &mut next_ahead), pr.why),
                };
                let ok = if flags {
                    let ok = d.bit(&mut m.right[context][prev_ok]);
                    prev_ok = usize::from(ok);
                    ok
                } else {
                    if left.is_none() {
                        left = Some(m.run_length.decode(&mut d) as usize);
                    }
                    let ok = left != Some(0);
                    left = if ok { left.map(|l| l - 1) } else { None };
                    ok
                };
                let actual = if ok {
                    guess
                } else {
                    let g = usize::from(guess.is_some());
                    if guess.is_some() && d.bit(&mut m.is_literal[guess_kind(guess) - 1]) {
                        None
                    } else {
                        let (glen, gdist) = guess.unwrap_or((0, 0));
                        let len = if guess.is_some() && d.bit(&mut m.same_len[0]) {
                            glen
                        } else {
                            m.len[g].decode(&mut d) as usize + MIN_MATCH
                        };
                        if len > plain.len() - pos {
                            return Err(Error::Corrupt);
                        }
                        let try_guess = guess.is_some() && gdist <= pos && pr.length_at(pos, gdist) >= len;
                        let dist = if try_guess && d.bit(&mut m.same_dist[0]) {
                            gdist
                        } else {
                            let cands = pr.candidates(pos, len, if try_guess { gdist } else { 0 });
                            let k = m.hop[g].decode(&mut d) as usize;
                            match k.cmp(&cands.len()) {
                                core::cmp::Ordering::Less => cands[k],
                                core::cmp::Ordering::Equal => d.direct(15) as usize + 1,
                                core::cmp::Ordering::Greater => return Err(Error::Corrupt),
                            }
                        };
                        if dist > pos || pr.length_at(pos, dist) < len {
                            return Err(Error::Corrupt);
                        }
                        Some((len, dist))
                    }
                };
                let t = match actual {
                    None => Token::Literal(*plain.get(pos).ok_or(Error::Corrupt)?),
                    #[allow(clippy::cast_possible_truncation)]
                    Some((len, dist)) => Token::Copy { len: len as u16, dist: dist as u16 },
                };
                follower.after(t);
                let len = token_len(t);
                pr.advance(pos, len);
                pos += len;
                tokens.push(t);
            }
            // The header (at most 563 bytes), the end code and the bits held; the tokens' room is
            // made 256 at a time (`put_tokens`).
            if !w.room(600) {
                return Err(Error::Limit);
            }
            if kind == 1 {
                put_tokens(&mut w, &tokens, &STATIC_LCODE, &STATIC_LLEN, &STATIC_DCODE, &STATIC_DLEN, max_out)?;
            } else {
                let h = decode_header(&mut d, &mut m, &mut trees, &tokens)?;
                write_header(&mut w, &h)?;
                let lit = usize::from(h.lit_codes);
                let (ll, dl) = h.lengths.split_at(lit);
                put_tokens(&mut w, &tokens, &codes_of(ll), ll, &codes_of(dl), dl, max_out)?;
            }
        }
        if w.out.len() > max_out {
            return Err(Error::Corrupt);
        }
        if last {
            break;
        }
    }
    if pos != plain.len() {
        return Err(Error::Corrupt);
    }
    let tail = m.tail.decode(&mut d);
    let pad = (8 - w.bits_in_byte()) % 8;
    if tail >> pad != 0 {
        return Err(Error::Corrupt);
    }
    if !w.room(8) {
        return Err(Error::Limit);
    }
    #[allow(clippy::cast_possible_truncation)]
    w.put(tail, pad as u32);
    w.align();
    if w.out.len() > max_out || !d.ended() {
        return Err(Error::Corrupt);
    }
    Ok(w.out)
}

#[allow(clippy::disallowed_methods)] // one tree's code lengths and runs: 316 entries at most
fn decode_header(d: &mut Decoder<'_>, m: &mut Model, trees: &mut Trees, tokens: &[Token]) -> Result<Header, Error> {
    let (lf, df) = frequencies(tokens);
    let (pl, pd) = trees.lengths(&lf, &df);
    if d.bit(&mut m.same_header) {
        let runs = trees.runs(&pl, &pd);
        let (cl, cl_codes) = trees.cl_lengths(&runs);
        #[allow(clippy::cast_possible_truncation)]
        return Ok(Header {
            lit_codes: pl.len() as u16,
            dist_codes: pd.len() as u8,
            cl_codes: cl_codes as u8,
            cl_lengths: cl,
            cl_symbols: runs,
            lengths: pl.iter().chain(&pd).copied().collect(),
        });
    }
    let (al, ad) = if d.bit(&mut m.same_codes) {
        (pl.clone(), pd.clone())
    } else {
        let lit = d.direct(5) as usize + 257;
        let dist = d.direct(5) as usize + 1;
        if lit > 286 || dist > 30 {
            return Err(Error::Corrupt);
        }
        #[allow(clippy::cast_possible_truncation)]
        let mut read = |n: usize, pred: &[u8]| -> Vec<u8> {
            (0..n).map(|i| m.lengths[pred.get(i).map_or(16, |&x| usize::from(x))].decode(d) as u8).collect()
        };
        let al = read(lit, &pl);
        let ad = read(dist, &pd);
        (al, ad)
    };
    let runs = if d.bit(&mut m.same_runs) {
        trees.runs(&al, &ad)
    } else {
        let total = al.len() + ad.len();
        let mut runs = Vec::new();
        let mut have = 0usize;
        while have < total {
            #[allow(clippy::cast_possible_truncation)]
            let sym = m.run.decode(d) as u8;
            let (extra, count) = match sym {
                0..=15 => (0, 1),
                16 => {
                    let e = d.direct(2);
                    (e, 3 + e as usize)
                }
                17 => {
                    let e = d.direct(3);
                    (e, 3 + e as usize)
                }
                18 => {
                    let e = d.direct(7);
                    (e, 11 + e as usize)
                }
                _ => return Err(Error::Corrupt),
            };
            #[allow(clippy::cast_possible_truncation)]
            runs.push((sym, extra as u8));
            have += count;
            if runs.len() > total + 1 {
                return Err(Error::Corrupt);
            }
        }
        runs
    };
    let (cl, cl_codes) = if d.bit(&mut m.same_cl) {
        trees.cl_lengths(&runs)
    } else {
        let n = d.direct(4) as usize + 4;
        let mut cl = [0u8; 19];
        for &k in &CL_ORDER[..n] {
            #[allow(clippy::cast_possible_truncation)]
            {
                cl[k] = d.direct(3) as u8;
            }
        }
        (cl, n)
    };
    #[allow(clippy::cast_possible_truncation)]
    Ok(Header {
        lit_codes: al.len() as u16,
        dist_codes: ad.len() as u8,
        cl_codes: cl_codes as u8,
        cl_lengths: cl,
        cl_symbols: runs,
        lengths: al.iter().chain(&ad).copied().collect(),
    })
}

fn write_header(w: &mut BitWriter, h: &Header) -> Result<(), Error> {
    if !(257..=286).contains(&h.lit_codes) || !(1..=30).contains(&h.dist_codes) || !(4..=19).contains(&h.cl_codes) {
        return Err(Error::Corrupt);
    }
    w.put(u32::from(h.lit_codes) - 257, 5);
    w.put(u32::from(h.dist_codes) - 1, 5);
    w.put(u32::from(h.cl_codes) - 4, 4);
    for &k in &CL_ORDER[..usize::from(h.cl_codes)] {
        w.put(u32::from(h.cl_lengths[k] & 7), 3);
    }
    let codes = codes_of(&h.cl_lengths);
    for &(sym, extra) in &h.cl_symbols {
        put_code(w, &codes, &h.cl_lengths, usize::from(sym))?;
        match sym {
            16 => w.put(u32::from(extra & 3), 2),
            17 => w.put(u32::from(extra & 7), 3),
            18 => w.put(u32::from(extra & 127), 7),
            _ => {}
        }
    }
    Ok(())
}

/// Sorts `v` by its first fields, ties in their order (as `sort_by_key` would), through the
/// `usize` sort the crate already has: index and key as one value (lists of fewer than 2^16
/// and keys below 2^48), else by insertion. Each sort instantiated for another element type
/// cost the encoder about 4 KB.
fn sort_by_first<T: Copy>(v: &mut Vec<(usize, T)>) {
    const INDEX_BITS: u32 = 16;
    let packs = v.len() < 1 << INDEX_BITS && v.iter().all(|r| r.0.checked_shl(INDEX_BITS).is_some_and(|k| k >> INDEX_BITS == r.0));
    if packs {
        let mut keys: Vec<usize> = v.iter().enumerate().map(|(i, r)| r.0 << INDEX_BITS | i).collect();
        keys.sort_unstable();
        let old = core::mem::take(v);
        v.extend(keys.iter().map(|&k| old[k & ((1 << INDEX_BITS) - 1)]));
    } else {
        for k in 1..v.len() {
            let mut j = k;
            while j > 0 && v[j - 1].0 > v[j].0 {
                v.swap(j - 1, j);
                j -= 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zlib::{Settings, deflate};
    use alloc::format;

    /// Wrong guesses that cannot be held (a growth failing, as on a 32-bit target past 34 M of
    /// them) give no corrections, never a panic (C20 sweep N10).
    #[test]
    fn wrong_guesses_that_cannot_be_held_give_no_corrections() {
        let text: Vec<u8> = (0..20_000u32).flat_map(|i| format!("line {} of {}\n", i % 977, i % 13).into_bytes()).collect();
        let raw = deflate(&text, Settings { level: 6, ..Settings::default() });
        let stream = inflate_tokens(&raw, usize::MAX).expect("a stream");
        let p = Params::level(6, 15, true, false, false, 15);
        assert!(encode_capped(&stream, p, usize::MAX, None, &mut Stats::default()).is_some());
        crate::faults::fail(0);
        assert!(encode_capped(&stream, p, usize::MAX, None, &mut Stats::default()).is_none());
    }

    /// A count of 2^32 reads as one past every stream on every target (32-bit targets: its high
    /// bit was shifted out and it read as 0, so a delta a 64-bit decoder refuses rebuilt another
    /// stream; C21 sweep).
    #[test]
    fn counts_past_the_address_space_read_as_too_many() {
        let mut e = Encoder::new();
        let mut m = Model::new();
        m.count_zeros.encode(&mut e, 31);
        m.count.encode(&mut e, 2);
        let bytes = e.finish();
        let mut m = Model::new();
        assert_eq!(decode_count(&mut Decoder::new(&bytes), &mut m), usize::try_from(2u64 << 31).unwrap_or(usize::MAX));
    }

    #[test]
    fn rebuilds_zlib_streams() {
        let text: Vec<u8> = (0..60_000u32).flat_map(|i| format!("line {} of {}\n", i % 977, i % 13).into_bytes()).collect();
        for level in [1u8, 4, 6, 9] {
            let raw = deflate(&text, Settings { level, ..Settings::default() });
            let c = corrections(&raw, 1 << 24).expect("corrections");

            assert_eq!(rebuild(&text, &c), Ok(raw.clone()));
            assert!(c.len() < 64, "level {level}: {} bytes", c.len());
        }
    }

    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn guesses_made_ahead_rebuild_the_same() {
        // Pixels: rows of a few colours with noise, so chains are long and guesses go wrong.
        let mut x = 99u32;
        let text: Vec<u8> = (0..700_000u32)
            .map(|i| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let colour = [0u8, 255, 128, 64][((i / 4096 + i / 37) % 4) as usize];
                if x >> 29 == 0 { colour ^ (x >> 20) as u8 & 3 } else { colour.wrapping_add((i % 4) as u8) }
            })
            .collect();
        let mut streams: Vec<(Vec<u8>, Vec<u8>)> = [6u8, 9, 10].iter().map(|&l| (text.clone(), miniz_oxide::deflate::compress_to_vec(&text, l))).collect();
        streams.push((text.clone(), deflate(&text, Settings { level: 7, mem_level: 3, ..Settings::default() })));
        // zlib's tokens with every fifth match moved to an older place holding the same bytes:
        // wrong guesses whose distances lie deep in the candidates' chains.
        // (Four letters at random: every chain is long, matches short enough for lazy steps.)
        let text: Vec<u8> = (0..1_000_000u32)
            .map(|_| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                b"acgt"[(x >> 28) as usize & 3]
            })
            .collect();
        let mut tokens = inflate_tokens(&deflate(&text, Settings { level: 9, ..Settings::default() }), 1 << 24).expect("inflates").tokens;
        let (mut pos, mut moved) = (0usize, 0);
        for (k, t) in tokens.iter_mut().enumerate() {
            if let Token::Copy { len, dist } = *t {
                let (l, d) = (usize::from(len), usize::from(dist));
                if k % 2 == 0
                    && let Some(far) = (d + 1..pos.min(WINDOW - 300)).rev().step_by(7).find(|&e| text[pos - e..pos - e + l] == text[pos..pos + l])
                {
                    *t = Token::Copy { len, dist: u16::try_from(far).expect("within the window") };
                    moved += 1;
                }
                pos += l;
            } else {
                pos += 1;
            }
        }
        assert!(moved > 500, "{moved} matches moved");
        let mut w = BitWriter::default();
        w.put(0b011, 3);
        put_tokens(&mut w, &tokens, &STATIC_LCODE, &STATIC_LLEN, &STATIC_DCODE, &STATIC_DLEN, usize::MAX).expect("codes for every token");
        w.align();
        streams.push((text, w.out));
        let mut ahead_used = 0;
        for (k, (text, raw)) in streams.iter().enumerate() {
            let c = corrections(raw, 1 << 24).expect("corrections");
            let one_by_one = |n: usize, f: &(dyn Fn(usize) -> Vec<Ahead> + Sync)| {
                ahead_used += n;
                (0..n).map(f).collect()
            };
            assert_eq!(rebuild_reusing_with(text, &c, None, 1 << 16, one_by_one).as_ref(), Ok(raw), "stream {k}");
        }
        assert!(ahead_used > 0, "no stream was rebuilt with guesses ahead");
    }

    /// Streams up to the full-trials bound have their best few settings coded in full, larger
    /// ones the best only; either way the corrections rebuild the stream.
    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn full_trials_follow_their_bound() {
        let mut x = 5u32;
        let text: Vec<u8> = (0..1_500_000u32)
            .map(|i| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                if x >> 28 == 0 { (x >> 20) as u8 } else { b"acgtn"[((i / 3 + (x >> 29)) % 5) as usize] }
            })
            .collect();
        let raw = miniz_oxide::deflate::compress_to_vec(&text, 6);
        let stream = inflate_tokens(&raw, 1 << 24).expect("inflates");
        let mut lens = Vec::new();
        for bound in [0, usize::MAX] {
            let c = corrections_if_up_to(&stream, &raw, None, &|_| true, bound).expect("corrections");
            assert_eq!(rebuild(&text, &c), Ok(raw.clone()));
            lens.push(c.len());
        }
        assert!(lens[1] <= lens[0], "{lens:?}");
        let n = stream.plain.len();
        assert!(n > SHORT_STREAM && n <= FULL_TRY_MAX);
        assert_eq!((full_tries(n, FULL_TRY_MAX), full_tries(n, 0), full_tries(n, usize::MAX)), (FULL_TRIES, 1, FULL_TRIES));
        assert_eq!(full_tries(n << 4, FULL_TRY_MAX), 1);
        assert_eq!(full_tries(n << 4, usize::MAX), FULL_TRIES);
    }

    #[test]
    fn miniz_code_lengths_are_complete_codes() {
        let mut seed = 7u32;
        for round in 0..200 {
            let n = [2usize, 3, 19, 30, 286][round % 5];
            let freq: Vec<u32> = (0..n)
                .map(|_| {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                    if seed >> 28 < 4 { 0 } else { (seed >> 8) % [3, 50, 5000, 60000][round % 4] + 1 }
                })
                .collect();
            for limit in [7usize, 15] {
                if n > 1 << limit {
                    continue;
                }
                let lengths = miniz_lengths(&freq, limit);
                let used = lengths.iter().filter(|&&l| l != 0).count();
                assert_eq!(used, freq.iter().filter(|&&f| f % 65536 != 0).count());
                assert!(lengths.iter().all(|&l| usize::from(l) <= limit));
                if used > 1 {
                    let kraft: u64 = lengths.iter().filter(|&&l| l != 0).map(|&l| 1u64 << (limit - usize::from(l))).sum();
                    assert_eq!(kraft, 1 << limit, "{freq:?}");
                }
            }
        }
        // Runs: a length sent once, then repeated (up to 6 at a time), zeros in runs.
        assert_eq!(miniz_runs(&[8, 8, 8, 8, 8, 0, 0, 0, 0], &[5]), vec![(8, 0), (16, 1), (17, 1), (5, 0)]);
    }

    #[test]
    fn guesses_from_a_base_stream() {
        // Literals only (zlib's Huffman-only strategy): the predictor guesses matches, the
        // base's tokens are right.
        let old: Vec<u8> = (0..40_000u32).flat_map(|i| format!("entry {} = {};\n", i % 501, i * 7 % 1003).into_bytes()).collect();
        let mut new = old.clone();
        new.splice(20_000..20_000, b"some inserted text".iter().copied());
        new[300_000] ^= 1;
        let settings = Settings { strategy: crate::zlib::Strategy::HuffmanOnly, ..Settings::default() };
        let (base_raw, raw) = (deflate(&old, settings), deflate(&new, settings));
        let stream = inflate_tokens(&raw, 1 << 24).expect("inflates");
        let base_stream = inflate_tokens(&base_raw, 1 << 24).expect("inflates");
        let base = Base::new(&base_stream).expect("small enough");
        let plain = corrections_inflated(&stream, &raw).expect("corrections");
        let c = corrections_reusing(&stream, &raw, Some(&base)).expect("corrections");
        assert!(reuses(&c) && !reuses(&plain));
        assert!(c.len() < plain.len(), "{} vs {}", c.len(), plain.len());
        assert_eq!(rebuild_reusing(&new, &c, Some(&base)), Ok(raw.clone()));
        assert_eq!(rebuild(&new, &c), Err(Error::Corrupt));
        // Another base gives other guesses: never a panic.
        let other = inflate_tokens(&deflate(&new[1000..], settings), 1 << 24).expect("inflates");
        let _ = rebuild_reusing(&new, &c, Base::new(&other).as_ref());
        // Without its base, a stream's corrections are as before.
        assert_eq!(corrections_reusing(&stream, &raw, None), Some(plain));
    }

    /// The guesses made ahead are given up where their table could take more than half of what
    /// a `Vec` holds: on 32-bit targets from 54 million plain bytes, where it panicked from 107
    /// million (council round 13 sweep); on 64-bit targets never in practice.
    #[test]
    fn guesses_ahead_fit_in_half_of_a_vec() {
        assert_eq!(size_of::<Ahead>(), 20);
        assert!(ahead_fits(1 << 20));
        assert_eq!(ahead_fits(54 << 20), usize::BITS > 32);
        assert!(!ahead_fits(usize::MAX));
    }

    #[test]
    fn rebuild_reusing_bounded_stops_at_limit() {
        // 400 empty stored blocks + final empty fixed block -> 2002 bytes decompressing to b"".
        let mut raw = [0x00u8, 0x00, 0x00, 0xff, 0xff].repeat(400);
        raw.extend_from_slice(&[0x03, 0x00]);
        let stream = inflate_tokens(&raw, 1024).expect("inflates");
        assert!(stream.plain.is_empty());
        let c = corrections_inflated(&stream, &raw).expect("corrections");
        assert_eq!(rebuild_reusing_bounded(b"", &c, None, raw.len(), usize::MAX, |_, _| Vec::new()), Ok(raw.clone()));
        assert_eq!(
            rebuild_reusing_bounded(b"", &c, None, raw.len() - 1, usize::MAX, |_, _| Vec::new()),
            Err(Error::Corrupt)
        );
        assert_eq!(
            rebuild_reusing_bounded(b"", &c, None, 64, usize::MAX, |_, _| Vec::new()),
            Err(Error::Corrupt)
        );
    }
}
