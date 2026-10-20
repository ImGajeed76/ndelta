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

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::Error;
use crate::inflate::{CL_ORDER, Coding, Header, Stream, Token, inflate_tokens};
use crate::rc::{Decoder, Encoder, Number, Prob, Tree, prob};
use crate::trees::{
    BASE_DIST, BASE_LENGTH, BitWriter, Blocks, EXTRA_DBITS, EXTRA_LBITS, LENGTH_CODE, STATIC_DCODE,
    STATIC_DLEN, STATIC_LCODE, STATIC_LLEN, dist_code, reverse,
};

/// First byte of corrections.
const VERSION: u8 = 1;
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
            self.hash_bits,
            self.window_bits,
        ]);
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
        let &[flags, hash_bits, window_bits] = data.get(at..)?.first_chunk::<3>()?;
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
        let ok = !(p.four && p.miniz)
            && (8..=16).contains(&hash_bits)
            && (9..=16).contains(&window_bits)
            && usize::from(p.nice) <= MAX_MATCH
            && p.nice >= 3
            && usize::from(p.lazy) <= MAX_MATCH
            && usize::from(p.good) <= MAX_MATCH
            && (1..=MAX_CHAIN).contains(&p.chain);
        ok.then_some((p, flags & 32 != 0, at + 3))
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
    /// Why the last guess is what it is (`WHY` contexts): no match, a match a filter
    /// dropped, a better one next (lazy), or a match of some length.
    why: usize,
}

/// Contexts of the right-guess flags (`Predictor::why`).
const WHY: usize = 6;

impl<'a> Predictor<'a> {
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
            why: 0,
        }
    }

    /// Bytes a string needs to be hashed (and a match to be found).
    const fn min(&self) -> usize {
        if self.p.four { 4 } else { MIN_MATCH }
    }

    #[inline(always)]
    fn hash(&self, at: usize) -> usize {
        if self.p.four {
            let b = u32::from_le_bytes([self.plain[at], self.plain[at + 1], self.plain[at + 2], self.plain[at + 3]]);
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
            if at < self.plain.len() && (self.plain[at] != self.plain[at - dist] || self.plain[at - 1] != self.plain[at - 1 - dist] || self.plain[pos] != self.plain[pos - dist]) {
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
                if at < n && self.plain[at] == self.plain[at - dist] && self.plain[at - 1] == self.plain[at - 1 - dist] {
                    found = Some(dist);
                    break;
                }
            }
            let Some(dist) = found else { continue };
            if self.plain[pos] != self.plain[pos - dist] || self.plain[pos + 1] != self.plain[pos + 1 - dist] {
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
    fn advance(&mut self, pos: usize, len: usize) {
        if !self.slow && len > self.lazy {
            // zlib's fast levels insert no strings inside long matches.
            self.insert_upto(pos + 1);
            self.inserted = self.inserted.max(pos + len);
        }
    }

    /// The distances of the chain at `pos` (up to `HOPS` of them) whose match is at least
    /// `len` long, `skip` left out.
    fn hash3(&self, at: usize) -> usize {
        let b = u32::from(self.plain[at]) | u32::from(self.plain[at + 1]) << 8 | u32::from(self.plain[at + 2]) << 16;
        (b.wrapping_mul(0x9e37_79b1) >> (32 - FALLBACK_BITS)) as usize
    }

    /// The distances of the chain at `pos` (up to `HOPS` of them), then of the three-byte
    /// chain, whose match is at least `len` long, `skip` left out.
    fn candidates(&mut self, pos: usize, len: usize, skip: usize) -> Vec<usize> {
        let mut out = Vec::new();
        let n = self.plain.len();
        if pos + self.min() <= n {
            self.walk(self.head[self.hash(pos)], &self.prev, pos, len, skip, &mut out);
        }
        if pos + MIN_MATCH > n {
            return out;
        }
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
                if dist != skip && end < self.plain.len() && self.plain[end] == self.plain[end - dist] && self.length_at(pos, dist) >= len {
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
                lit[257 + usize::from(LENGTH_CODE[usize::from(len) - 3])] += 1;
                dist[dist_code(usize::from(d) - 1)] += 1;
            }
        }
    }
    (lit, dist)
}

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
}

/// The make-up of the corrections of `stream` (research).
#[must_use]
pub fn stats(stream: &Stream) -> Stats {
    let best = choose(stream)[0];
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

/// The predictor's wrong guesses over `stream`'s tokens up to the plain offset `stop`, over
/// the plain ranges `sample` only (if given), and each token's guess context (`why`).
fn guesses_in(
    stream: &Stream,
    p: Params,
    stop: usize,
    sample: Option<&[(usize, usize)]>,
    st: &mut Stats,
    mut why: Option<&mut Vec<u8>>,
) -> Vec<Wrong> {
    let mut pr = Predictor::new(&stream.plain, p);
    let mut out = Vec::new();
    let mut pos = 0;
    let mut index = 0;
    for b in &stream.blocks {
        if let Coding::Stored { len, .. } = b.coding {
            pos += usize::from(len);
            continue;
        }
        for &t in &stream.tokens[b.tokens.clone()] {
            if let Some(ranges) = sample {
                // Only the sampled stretches are guessed; the chains of the window before
                // each are filled.
                let len = token_len(t);
                let inside = ranges.iter().any(|&(from, to)| pos >= from && pos < to);
                if !inside {
                    if !ranges.iter().any(|&(from, _)| pos < from && pos + WINDOW >= from) {
                        pr.inserted = pr.inserted.max(pos + len);
                    }
                    pr.carry = None;
                    pos += len;
                    index += 1;
                    if ranges.iter().all(|&(_, to)| pos >= to) {
                        return out;
                    }
                    continue;
                }
            }
            let guess = pr.predict(pos);
            if let Some(w) = why.as_mut() {
                #[allow(clippy::cast_possible_truncation)]
                w.push(pr.why as u8);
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
                if let Some((len, dist)) = actual.filter(|_| sample.is_none()) {
                    let gdist = guess.map_or(0, |g| g.1);
                    w.try_guess = guess.is_some() && gdist <= pos && pr.length_at(pos, gdist) >= len;
                    if !w.try_guess || dist != gdist {
                        let cands = pr.candidates(pos, len, if w.try_guess { gdist } else { 0 });
                        w.candidates = cands.len();
                        w.hop = cands.iter().position(|&d| d == dist).unwrap_or(cands.len());
                        st.off_chain += usize::from(w.hop == cands.len());
                    }
                }
                out.push(w);
            }
            let len = token_len(t);
            pr.advance(pos, len);
            pos += len;
            index += 1;
            if pos >= stop {
                return out;
            }
        }
    }
    out
}


fn encode_count(e: &mut Encoder, m: &mut Model, count: usize) {
    #[allow(clippy::cast_possible_truncation)]
    let tz = if count == 0 { 0 } else { count.trailing_zeros().min(31) };
    m.count_zeros.encode(e, tz);
    #[allow(clippy::cast_possible_truncation)]
    m.count.encode(e, (count >> tz) as u32);
}

fn decode_count(d: &mut Decoder<'_>, m: &mut Model) -> usize {
    let tz = m.count_zeros.decode(d);
    (m.count.decode(d) as usize).checked_shl(tz).unwrap_or(usize::MAX)
}

/// Codes the tokens of `stream` (inflated with its tokens) against the predictor: the
/// smaller of the two ways to say which guesses are wrong (runs, or a flag per token in the
/// context of the guess), and which it is (flags).
fn encode_inner(stream: &Stream, p: Params, st: &mut Stats) -> (bool, Vec<u8>) {
    let mut why = Vec::new();
    let wrongs = guesses_in(stream, p, usize::MAX, None, st, Some(&mut why));
    let mut best: Option<(bool, Vec<u8>)> = None;
    for flags in [false, true] {
        let mut stats = st.clone();
        let out = code(stream, &wrongs, &why, flags, &mut stats);
        if best.as_ref().is_none_or(|b| out.len() < b.1.len()) {
            best = Some((flags, out));
            *st = stats;
        }
    }
    best.unwrap_or_default()
}

/// [`encode_inner`]'s coding one way.
fn code(stream: &Stream, wrongs: &[Wrong], why: &[u8], flags: bool, st: &mut Stats) -> Vec<u8> {
    let mut e = Encoder::new();
    let mut prev_ok = 1usize;
    let mut m = Model::new();
    let mut blocks = Blocks::new(2, false, false);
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
            let (same, same_codes) = encode_header(&mut e, &mut m, &mut blocks, h, tokens);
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

fn encode_header(e: &mut Encoder, m: &mut Model, blocks: &mut Blocks, h: &Header, tokens: &[Token]) -> (bool, bool) {
    let (lf, df) = frequencies(tokens);
    let (pl, pd) = blocks.zlib_lengths(&lf, &df);
    let lit = usize::from(h.lit_codes);
    let (al, ad) = h.lengths.split_at(lit);
    let runs = Blocks::zlib_runs(al, ad);
    let (cl, cl_codes) = blocks.zlib_cl_lengths(&h.cl_symbols);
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
fn choose(stream: &Stream) -> Vec<Params> {
    // Stretches spread over the text (a stream can change its ways after its start): short
    // ones to rank the settings, longer ones to pick among the best few.
    let n = stream.plain.len();
    let stretches = |piece: usize| -> Vec<(usize, usize)> {
        let piece = piece.min(n / 4).max(1);
        [0, n / 3, 2 * n / 3, n - n / 10].iter().map(|&at| (at, (at + piece).min(n))).collect()
    };
    let (short, long) = (stretches(TRIAL / 16), stretches(TRIAL / 4));
    let wrong = |p: Params, ranges: &[(usize, usize)]| guesses_in(stream, p, usize::MAX, Some(ranges), &mut Stats::default(), None).len();
    let far = stream.tokens.iter().map(|t| if let Token::Copy { dist, .. } = *t { usize::from(dist) } else { 0 }).max().unwrap_or(0);
    let window_bits = (9..16u8).find(|&w| (1usize << w) - (MAX_MATCH + MIN_MATCH + 1) >= far).unwrap_or(16);
    let mut ranked: Vec<(usize, Params)> = Vec::new();
    let rank = |p: Params, ranked: &mut Vec<(usize, Params)>| {
        let w = wrong(p, &short);
        #[cfg(feature = "std")]
        if std::env::var_os("NDCHOOSE").is_some() {
            std::eprintln!("{p:?}: {w}");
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
    ranked.sort_by_key(|r| r.0);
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
    if base.window_bits == 15 {
        rank(Params { window_bits: 16, ..base }, &mut ranked);
    }
    ranked.sort_by_key(|r| r.0);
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
            if t == c {
                continue;
            }
            let w = wrong(t, &short);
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
    ranked.sort_by_key(|r| r.0);
    // The best few on the short stretches, and the best before tuning (tuning can fit the
    // short stretches only), ranked on the long ones.
    let mut finalists: Vec<(usize, Params)> = Vec::new();
    for p in ranked.iter().take(4).map(|r| r.1).chain(untuned) {
        if !finalists.iter().any(|f| f.1 == p) {
            finalists.push((wrong(p, &long), p));
        }
    }
    finalists.sort_by_key(|f| f.0);
    finalists.into_iter().map(|f| f.1).collect()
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

/// As [`corrections`], for a stream already inflated with its tokens.
#[must_use]
pub fn corrections_inflated(stream: &Stream, raw: &[u8]) -> Option<Vec<u8>> {
    // Up to `FULL_TRIES` of the finalists coded in full where the text is small enough.
    let finalists = choose(stream);
    let tries = if stream.plain.len() <= FULL_TRY_MAX { FULL_TRIES } else { 1 };
    let mut best: Option<Vec<u8>> = None;
    for p in finalists.into_iter().take(tries) {
        let mut out = vec![VERSION];
        let (flags, body) = encode_inner(stream, p, &mut Stats::default());
        p.write(&mut out, flags);
        out.extend_from_slice(&body);
        if best.as_ref().is_none_or(|b| out.len() < b.len()) {
            best = Some(out);
        }
    }
    let out = best?;
    (rebuild(&stream.plain, &out).ok()? == raw).then_some(out)
}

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

fn put_tokens(w: &mut BitWriter, tokens: &[Token], lcodes: &[u16], llens: &[u8], dcodes: &[u16], dlens: &[u8]) -> Result<(), Error> {
    for &t in tokens {
        match t {
            Token::Literal(b) => put_code(w, lcodes, llens, usize::from(b))?,
            Token::Copy { len, dist } => {
                let l = usize::from(len) - 3;
                let code = usize::from(LENGTH_CODE[l]);
                put_code(w, lcodes, llens, 257 + code)?;
                let extra = u32::from(EXTRA_LBITS[code]);
                if extra > 0 {
                    #[allow(clippy::cast_possible_truncation)]
                    w.put(l as u32 - u32::from(BASE_LENGTH[code]), extra);
                }
                let d = usize::from(dist) - 1;
                let code = dist_code(d);
                put_code(w, dcodes, dlens, code)?;
                let extra = u32::from(EXTRA_DBITS[code]);
                if extra > 0 {
                    #[allow(clippy::cast_possible_truncation)]
                    w.put(d as u32 - u32::from(BASE_DIST[code]), extra);
                }
            }
        }
    }
    put_code(w, lcodes, llens, 256)
}

/// Rebuilds the raw deflate stream from its plain text and `corrections`.
///
/// # Errors
/// [`Error::Corrupt`] if the corrections are not ones [`corrections`] wrote for this text.
#[allow(clippy::too_many_lines, clippy::many_single_char_names)]
pub fn rebuild(plain: &[u8], corrections: &[u8]) -> Result<Vec<u8>, Error> {
    if corrections.first() != Some(&VERSION) {
        return Err(Error::Corrupt);
    }
    let (p, flags, used) = Params::read(&corrections[1..]).ok_or(Error::Corrupt)?;
    let mut d = Decoder::new(&corrections[1 + used..]);
    let mut prev_ok = 1usize;
    let mut m = Model::new();
    let mut pr = Predictor::new(plain, p);
    let mut blocks = Blocks::new(2, false, false);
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
        w.put(u32::from(last) | kind << 1, 3);
        if kind == 0 {
            let len = if d.bit(&mut m.same_stored) { prev_stored } else { d.direct(16) as usize };
            prev_stored = len;
            let padding = m.padding.decode(&mut d);
            let pad = (8 - w.bit_len() % 8) % 8;
            if pad < 32 && padding >> pad != 0 {
                return Err(Error::Corrupt);
            }
            #[allow(clippy::cast_possible_truncation)]
            w.put(padding, pad as u32);
            w.align();
            let bytes = plain.get(pos..pos + len).ok_or(Error::Corrupt)?;
            #[allow(clippy::cast_possible_truncation)]
            {
                w.out.extend_from_slice(&(len as u16).to_le_bytes());
                w.out.extend_from_slice(&(!(len as u16)).to_le_bytes());
            }
            w.out.extend_from_slice(bytes);
            pos += len;
        } else {
            let count = if d.bit(&mut m.same_count[kind as usize]) { prev_count } else { decode_count(&mut d, &mut m) };
            if count > plain.len() - pos + 1 {
                return Err(Error::Corrupt);
            }
            prev_count = count;
            tokens.clear();
            for _ in 0..count {
                let guess = pr.predict(pos);
                let ok = if flags {
                    let ok = d.bit(&mut m.right[pr.why][prev_ok]);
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
                let len = token_len(t);
                pr.advance(pos, len);
                pos += len;
                tokens.push(t);
            }
            if kind == 1 {
                put_tokens(&mut w, &tokens, &STATIC_LCODE, &STATIC_LLEN, &STATIC_DCODE, &STATIC_DLEN)?;
            } else {
                let h = decode_header(&mut d, &mut m, &mut blocks, &tokens)?;
                write_header(&mut w, &h)?;
                let lit = usize::from(h.lit_codes);
                let (ll, dl) = h.lengths.split_at(lit);
                put_tokens(&mut w, &tokens, &codes_of(ll), ll, &codes_of(dl), dl)?;
            }
        }
        if last {
            break;
        }
    }
    if pos != plain.len() {
        return Err(Error::Corrupt);
    }
    let tail = m.tail.decode(&mut d);
    let pad = (8 - w.bit_len() % 8) % 8;
    if tail >> pad != 0 {
        return Err(Error::Corrupt);
    }
    #[allow(clippy::cast_possible_truncation)]
    w.put(tail, pad as u32);
    w.align();
    if d.overrun() {
        return Err(Error::Corrupt);
    }
    Ok(w.out)
}

fn decode_header(d: &mut Decoder<'_>, m: &mut Model, blocks: &mut Blocks, tokens: &[Token]) -> Result<Header, Error> {
    let (lf, df) = frequencies(tokens);
    let (pl, pd) = blocks.zlib_lengths(&lf, &df);
    if d.bit(&mut m.same_header) {
        let runs = Blocks::zlib_runs(&pl, &pd);
        let (cl, cl_codes) = blocks.zlib_cl_lengths(&runs);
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
        Blocks::zlib_runs(&al, &ad)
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
        blocks.zlib_cl_lengths(&runs)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zlib::{Settings, deflate};
    use alloc::format;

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
}
