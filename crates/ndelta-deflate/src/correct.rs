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
/// zlib's farthest match for a 32 KB window.
const MAX_DIST: usize = WINDOW - (MAX_MATCH + MIN_MATCH + 1);
const TOO_FAR: usize = 4096;
/// Candidates walked to place a distance the guess got wrong.
const HOPS: usize = 4096;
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Params {
    level: u8,
    hash_bits: u8,
    too_far: bool,
    filtered: bool,
}

impl Params {
    fn write(self, out: &mut Vec<u8>) {
        out.extend_from_slice(&[self.level, self.hash_bits, u8::from(self.too_far) | u8::from(self.filtered) << 1]);
    }

    fn read(data: &[u8]) -> Option<Self> {
        let &[level, hash_bits, flags] = data.first_chunk::<3>()?;
        ((1..=9).contains(&level) && (8..=16).contains(&hash_bits) && flags < 4).then_some(Self {
            level,
            hash_bits,
            too_far: flags & 1 != 0,
            filtered: flags & 2 != 0,
        })
    }
}

/// A zlib-like guess at each token of the plain text.
struct Predictor<'a> {
    plain: &'a [u8],
    head: Vec<u32>,
    prev: Vec<u32>,
    mask: usize,
    shift: u32,
    /// Positions below this are in the chains (or deliberately left out).
    inserted: usize,
    good: usize,
    lazy: usize,
    nice: usize,
    chain: usize,
    slow: bool,
    p: Params,
    /// The search at the next position made for lazy matching: position, length it had to
    /// beat, result.
    carry: Option<(usize, usize, Option<(usize, usize)>)>,
}

impl<'a> Predictor<'a> {
    fn new(plain: &'a [u8], p: Params) -> Self {
        let (good, lazy, nice, chain) = LEVELS[usize::from(p.level) - 1];
        Self {
            plain,
            head: vec![0; 1 << p.hash_bits],
            prev: vec![0; WINDOW],
            mask: (1 << p.hash_bits) - 1,
            shift: u32::from(p.hash_bits).div_ceil(3),
            inserted: 0,
            good,
            lazy,
            nice,
            chain,
            slow: p.level >= 4,
            p,
            carry: None,
        }
    }

    #[inline(always)]
    fn hash(&self, at: usize) -> usize {
        let b = &self.plain[at..at + 3];
        ((usize::from(b[0]) << (2 * self.shift)) ^ (usize::from(b[1]) << self.shift) ^ usize::from(b[2])) & self.mask
    }

    fn insert_upto(&mut self, end: usize) {
        while self.inserted < end {
            let at = self.inserted;
            if at + MIN_MATCH <= self.plain.len() {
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
        if pos + MIN_MATCH > self.plain.len() {
            return None;
        }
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
            if dist > MAX_DIST {
                break;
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

    /// A match zlib drops (filtered, or three bytes from far).
    fn keep(&self, m: Option<(usize, usize)>) -> Option<(usize, usize)> {
        m.filter(|&(len, dist)| {
            !(self.slow && ((self.p.filtered && len <= 5) || (self.p.too_far && len == MIN_MATCH && dist > TOO_FAR)))
        })
    }

    /// The guess at `pos`: a match (length, distance) or a literal.
    fn predict(&mut self, pos: usize) -> Option<(usize, usize)> {
        let n = self.plain.len();
        if pos + MIN_MATCH > n {
            return None;
        }
        self.insert_upto(pos);
        let m0 = match self.carry.take() {
            Some((at, _, Some(m))) if at == pos => Some(m),
            _ => self.keep(self.search(pos, MIN_MATCH - 1)),
        };
        let (len, _) = m0?;
        if !self.slow || len >= self.lazy || pos + 1 + MIN_MATCH > n {
            return m0;
        }
        self.insert_upto(pos + 1);
        let m1 = self.keep(self.search(pos + 1, len));
        self.carry = Some((pos + 1, len, m1));
        if m1.is_some() { None } else { m0 }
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
    fn candidates(&self, pos: usize, len: usize, skip: usize) -> Vec<usize> {
        let mut out = Vec::new();
        if pos + MIN_MATCH > self.plain.len() {
            return out;
        }
        let mut link = self.head[self.hash(pos)];
        let mut hops = 0;
        while link != 0 && hops < HOPS {
            let c = link as usize - 1;
            hops += 1;
            if c < pos {
                let dist = pos - c;
                if dist > WINDOW {
                    break;
                }
                if dist != skip && self.length_at(pos, dist) >= len {
                    out.push(dist);
                }
            }
            link = self.prev[c & (WINDOW - 1)];
            if link as usize > c {
                break;
            }
        }
        out
    }
}

fn common(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    crate::zlib::common(&a[..n], &b[..n])
}

/// Adaptive probabilities of the corrections.
struct Model {
    ok: [[Prob; 2]; 3],
    is_literal: [Prob; 2],
    same_len: [Prob; 2],
    len: [Tree; 2],
    same_dist: [Prob; 2],
    hop: [Number; 2],
    kind: [Tree; 4],
    last: [Prob; 3],
    same_count: [Prob; 3],
    count: Number,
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
            ok: [[prob(); 2]; 3],
            is_literal: [prob(); 2],
            same_len: [prob(); 2],
            len: [Tree::new(8), Tree::new(8)],
            same_dist: [prob(); 2],
            hop: [Number::new(), Number::new()],
            kind: [Tree::new(2), Tree::new(2), Tree::new(2), Tree::new(2)],
            last: [prob(); 3],
            same_count: [prob(); 3],
            count: Number::new(),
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

/// Codes the tokens of `stream` (inflated with its tokens) against the predictor.
fn encode_with(stream: &Stream, p: Params, stop: usize) -> (Vec<u8>, usize) {
    let mut e = Encoder::new();
    let mut m = Model::new();
    let mut pr = Predictor::new(&stream.plain, p);
    let mut blocks = Blocks::new(2, false, false);
    let (mut prev_kind, mut prev_count, mut prev_stored, mut prev_ok) = (3usize, 0usize, 0usize, 1usize);
    let mut wrong = 0;
    let mut pos = 0;
    for b in &stream.blocks {
        let kind = kind_of(&b.coding);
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
            pos += usize::from(len);
            continue;
        }
        let tokens = &stream.tokens[b.tokens.clone()];
        let same = tokens.len() == prev_count;
        e.bit(&mut m.same_count[kind as usize], same);
        if !same {
            #[allow(clippy::cast_possible_truncation)]
            m.count.encode(&mut e, tokens.len() as u32);
        }
        prev_count = tokens.len();
        for &t in tokens {
            let guess = pr.predict(pos);
            let gk = guess_kind(guess);
            let actual = match t {
                Token::Literal(_) => None,
                Token::Copy { len, dist } => Some((usize::from(len), usize::from(dist))),
            };
            let ok = guess == actual;
            e.bit(&mut m.ok[gk][prev_ok], ok);
            prev_ok = usize::from(ok);
            if !ok {
                wrong += 1;
                let g = usize::from(guess.is_some());
                if guess.is_some() {
                    e.bit(&mut m.is_literal[0], actual.is_none());
                }
                if let Some((len, dist)) = actual {
                    let (glen, gdist) = guess.unwrap_or((0, 0));
                    if guess.is_some() {
                        e.bit(&mut m.same_len[0], len == glen);
                    }
                    if guess.is_none() || len != glen {
                        #[allow(clippy::cast_possible_truncation)]
                        m.len[g].encode(&mut e, (len - MIN_MATCH) as u32);
                    }
                    let try_guess = guess.is_some() && gdist <= pos && pr.length_at(pos, gdist) >= len;
                    if try_guess {
                        e.bit(&mut m.same_dist[0], dist == gdist);
                    }
                    if !try_guess || dist != gdist {
                        let cands = pr.candidates(pos, len, if try_guess { gdist } else { 0 });
                        let k = cands.iter().position(|&d| d == dist).unwrap_or(cands.len());
                        #[allow(clippy::cast_possible_truncation)]
                        m.hop[g].encode(&mut e, k as u32);
                        if k == cands.len() {
                            #[allow(clippy::cast_possible_truncation)]
                            e.direct((dist - 1) as u32, 15);
                        }
                    }
                }
            }
            let len = token_len(t);
            pr.advance(pos, len);
            pos += len;
            if pos >= stop {
                return (Vec::new(), wrong);
            }
        }
        if let Coding::Dynamic(h) = &b.coding {
            encode_header(&mut e, &mut m, &mut blocks, h, tokens);
        }
    }
    m.tail.encode(&mut e, u32::from(stream.tail_bits));
    (e.finish(), wrong)
}

fn encode_header(e: &mut Encoder, m: &mut Model, blocks: &mut Blocks, h: &Header, tokens: &[Token]) {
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
        return;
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
}

/// Every predictor setting tried, the likely ones first.
fn settings() -> Vec<Params> {
    let mut out = Vec::new();
    for hash_bits in [15u8, 16, 14, 13] {
        for level in [9u8, 6, 8, 7, 5, 4, 1, 2, 3] {
            out.push(Params { level, hash_bits, too_far: true, filtered: false });
        }
    }
    for level in [9u8, 6, 8, 7, 5, 4] {
        out.push(Params { level, hash_bits: 15, too_far: true, filtered: true });
        out.push(Params { level, hash_bits: 15, too_far: false, filtered: false });
    }
    out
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
    let trial = TRIAL.min(stream.plain.len());
    let best = settings()
        .into_iter()
        .map(|p| (encode_with(stream, p, trial.max(1)).1, p))
        .min_by_key(|&(wrong, _)| wrong)?
        .1;
    let (body, _) = encode_with(stream, best, usize::MAX);
    let mut out = vec![VERSION];
    best.write(&mut out);
    out.extend_from_slice(&body);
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
                    w.put(l as u32 - u32::from(BASE_LENGTH[code]), extra);
                }
                let d = usize::from(dist) - 1;
                let code = dist_code(d);
                put_code(w, dcodes, dlens, code)?;
                let extra = u32::from(EXTRA_DBITS[code]);
                if extra > 0 {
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
pub fn rebuild(plain: &[u8], corrections: &[u8]) -> Result<Vec<u8>, Error> {
    if corrections.first() != Some(&VERSION) {
        return Err(Error::Corrupt);
    }
    let p = Params::read(&corrections[1..]).ok_or(Error::Corrupt)?;
    let mut d = Decoder::new(&corrections[4..]);
    let mut m = Model::new();
    let mut pr = Predictor::new(plain, p);
    let mut blocks = Blocks::new(2, false, false);
    let mut w = BitWriter::default();
    let (mut prev_kind, mut prev_count, mut prev_stored, mut prev_ok) = (3usize, 0usize, 0usize, 1usize);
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
            let count = if d.bit(&mut m.same_count[kind as usize]) { prev_count } else { m.count.decode(&mut d) as usize };
            if count > plain.len() - pos + 1 {
                return Err(Error::Corrupt);
            }
            prev_count = count;
            tokens.clear();
            for _ in 0..count {
                let guess = pr.predict(pos);
                let gk = guess_kind(guess);
                let ok = d.bit(&mut m.ok[gk][prev_ok]);
                prev_ok = usize::from(ok);
                let actual = if ok {
                    guess
                } else {
                    let g = usize::from(guess.is_some());
                    if guess.is_some() && d.bit(&mut m.is_literal[0]) {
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
                                std::cmp::Ordering::Less => cands[k],
                                std::cmp::Ordering::Equal => d.direct(15) as usize + 1,
                                std::cmp::Ordering::Greater => return Err(Error::Corrupt),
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
