//! zlib's lazy matching (levels 4–9) of a stream that is mostly another's, the base's: where
//! the plain text is the base's, the tokens are taken from the base's stream, deflating only
//! around the changes and where the encoder says the base's tokens are not the stream's.
//!
//! At these levels the step after a copy starts afresh (no literal waiting, no match to
//! beat) and every position goes into the hash chains, so a parse started at the end of a
//! copy, with the window one deflate holds there, makes zlib's tokens from there on. A parse
//! here, where it is at the end of a copy, its last [`AGREE`] tokens are the base's last before
//! one of the base's tokens after a copy, and the plain text around both is the same, joins
//! the base's parse: the base's tokens are taken while the text they read ahead stays the
//! same, their copies are from text that is the base's (or the same as the base's source), and
//! no exception (a position where the base's token is not the stream's: the window back saw a
//! change) is reached, up to the end of the last copy; the parse goes on from there.
//!
//! The text is cut into pieces whose size depends on its length alone, each followed on its
//! own (on any threads) from a fresh start at its cut, noting where its copies end. The parse
//! coming from before a cut runs on, deflating, until it is at the end of a copy where the
//! piece's is: from there the piece's tokens are zlib's. Blocks are found from the tokens
//! afterwards, as for [`deflate_parallel`](super::deflate_parallel). The encoder follows with
//! the stream's tokens at hand (`check`) and notes the exceptions, piece by piece; a decoder
//! given them makes the same decisions, and so the same tokens.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use super::par::{Piece, Rec, join, lazy, take, write};
use super::{Deflater, MAX_MATCH, POS, Settings, common};
use crate::inflate::{Block, COPY, Coding, STORED, Stream, Token};

/// Plain bytes after a token's last that its steps may read (lazy matching's step one on
/// reads `MAX_MATCH` from there; four-byte hashes three past a position).
const AHEAD: usize = MAX_MATCH + 4;
/// Bytes on each side of a token's start that find it ([`Following::find`]).
const KEY: usize = 8;
/// Tokens the parse must have made as the base's before it joins the base's.
const AGREE: usize = 128;
/// The lazy state of a step after a copy (`Deflater::lazy_state`: nothing waiting, the match
/// to beat of `MIN_MATCH - 1`).
const FRESH: u32 = 2 << 16;
/// Plain bytes compared at a time while the text ahead is checked.
const CHUNK: usize = 4096;
/// Pieces are at least this long, and at most [`PIECES`] of them (shorter than the full
/// rebuild's 512 KiB: with 1 MiB, npm's 1.5 MB streams followed on two threads, slower than
/// rebuilding them on all; socket.io 47 -> 16 ms, exceptions the same).
const PIECE_MIN: usize = 1 << 18;
const PIECES: usize = 64;
/// Plain bytes after a cut in which the parse from before may join the piece's.
const RECORD: usize = 1 << 16;
/// Bytes between the positions [`Following::followable`] looks up where the texts differ (a
/// lookup is mostly a cache miss: every byte took 0.43 s over gdb's 125 MB of changed text).
const PROBE_STEP: usize = 8;

/// A base stream to follow ([`follow_tokens`]): its plain text and packed tokens
/// (`inflate::inflate_packed`), where each token starts, and the tokens that come right after
/// a copy found by the bytes around their start.
pub struct Following<'b> {
    plain: &'b [u8],
    tokens: Vec<u32>,
    starts: Vec<u32>,
    /// By the hash of the bytes around a token's start ([`Following::hash`]): the last such
    /// token after a copy (its index plus one, in the bits of `index`), and above it bits of
    /// that hash, so a lookup whose bytes cannot be the token's is turned away without reading
    /// the token's start and text (which a later compare would find different).
    table: Vec<u32>,
    bits: u32,
    index_bits: u32,
    index: u32,
}

impl core::fmt::Debug for Following<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Following").finish_non_exhaustive()
    }
}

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

/// A packed token (not a stored block) as a token.
#[allow(clippy::cast_possible_truncation)]
const fn unpack(v: u32) -> Token {
    if v & COPY != 0 { Token::Copy { len: ((v >> 16) & 0x1ff) as u16, dist: v as u16 } } else { Token::Literal(v as u8) }
}

/// The length of a token's text.
const fn token_len(t: Token) -> usize {
    match t {
        Token::Literal(_) => 1,
        Token::Copy { len, .. } => len as usize,
    }
}

impl<'b> Following<'b> {
    /// The base stream of plain text `plain` and packed tokens `tokens`, if they make that
    /// text's length (and it is under 4 GiB).
    #[must_use]
    pub fn new(plain: &'b [u8], tokens: Vec<u32>) -> Option<Self> {
        Self::try_new(plain, tokens).ok()
    }

    /// [`Following::new`], with the tokens given back where they do not make the text (so a
    /// caller that needs them after need not keep a copy).
    ///
    /// # Errors
    /// The tokens, where they do not make the text's length or it is 4 GiB or more.
    #[allow(clippy::disallowed_methods)] // one start a 64 tokens and the tables of a stream held, exactly
    pub fn try_new(plain: &'b [u8], tokens: Vec<u32>) -> Result<Self, Vec<u32>> {
        if u32::try_from(plain.len()).is_err() {
            return Err(tokens);
        }
        let bits = (tokens.len() / 2).next_power_of_two().trailing_zeros().clamp(10, 24);
        // Token indexes plus one are at most `tokens.len()`.
        let index_bits = usize::BITS - tokens.len().leading_zeros();
        let index = u32::MAX.checked_shr(32u32.saturating_sub(index_bits)).unwrap_or(0);
        let mut base = Self { plain, starts: Vec::with_capacity(tokens.len()), tokens, table: vec![0; 1 << bits], bits, index_bits, index };
        // Summed in 64 bits, and checked against the text before it is narrowed or hashed at: on
        // 32-bit targets tokens past the text could wrap to its length, or hash past the end of
        // the address space. Tokens that pass the text do not make it.
        let mut pos = 0u64;
        let mut after_copy = false;
        for j in 0..base.tokens.len() {
            if pos > plain.len() as u64 {
                return Err(base.tokens);
            }
            let v = base.tokens[j];
            #[allow(clippy::cast_possible_truncation)]
            base.starts.push(pos as u32);
            #[allow(clippy::cast_possible_truncation)] // within the text (checked above)
            if after_copy
                && j >= AGREE
                && let Some(h) = Self::hash(plain, pos as usize)
            {
                #[allow(clippy::cast_possible_truncation)]
                {
                    let (slot, entry) = (base.slot(h), (j as u32 + 1) | base.tag(h));
                    base.table[slot] = entry;
                }
            }
            after_copy = v & COPY != 0;
            pos += packed_len(v) as u64;
        }
        if pos == plain.len() as u64 { Ok(base) } else { Err(base.tokens) }
    }

    /// The packed tokens it was made from.
    #[must_use]
    pub fn into_tokens(self) -> Vec<u32> {
        self.tokens
    }

    /// The hash of the [`KEY`] bytes on each side of `at` in `plain`.
    fn hash(plain: &[u8], at: usize) -> Option<u64> {
        let bytes = plain.get(at.checked_sub(KEY)?..at + KEY)?;
        let a = u64::from_le_bytes(bytes[..KEY].try_into().ok()?);
        let b = u64::from_le_bytes(bytes[KEY..].try_into().ok()?);
        let h = a.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ b.wrapping_mul(0xc2b2_ae3d_27d4_eb4f).rotate_left(29);
        Some(h.wrapping_mul(0x1656_67b1_9e37_79f9))
    }

    /// The table's slot for hash `h` (its top bits).
    #[allow(clippy::cast_possible_truncation)]
    const fn slot(&self, h: u64) -> usize {
        (h >> (64 - self.bits)) as usize
    }

    /// Bits of hash `h` other than the slot's, above the index in an entry (none if the index
    /// takes all 32).
    #[allow(clippy::cast_possible_truncation)]
    fn tag(&self, h: u64) -> u32 {
        ((h >> 8) as u32).checked_shl(self.index_bits).unwrap_or(0)
    }

    /// The token after a copy that the bytes around `at` of `plain` may start (by their hash,
    /// unless its tag says the bytes differ).
    fn lookup(&self, plain: &[u8], at: usize) -> Option<usize> {
        let h = Self::hash(plain, at)?;
        let e = self.table[self.slot(h)];
        if e & !self.index != self.tag(h) {
            return None;
        }
        ((e & self.index) as usize).checked_sub(1)
    }

    /// The base's tokens up to `bytes` of its text, unless a stored block comes first (whose
    /// bytes no settings check).
    pub(super) fn first_tokens(&self, bytes: usize) -> Option<Vec<Token>> {
        let n = self.starts.partition_point(|&s| (s as usize) < bytes);
        let first = &self.tokens[..n];
        first.iter().all(|&v| v & STORED == 0).then(|| first.iter().map(|&v| unpack(v)).collect())
    }

    /// The base's plain text.
    pub(super) const fn plain(&self) -> &[u8] {
        self.plain
    }

    /// About how many bytes of `plain` following can take from the base: in its stretches
    /// equal to the base at one offset, the base's tokens but those whose copy reaches back
    /// before the stretch to other text, and after each start and each such copy the bytes a
    /// parse takes to rejoin the base's (`AGREE` tokens of the base's average length, and
    /// `AHEAD`). A hash every `PROBE_STEP` bytes where the texts differ (a stretch is
    /// found from any token in it after a copy, then extended back) and a look at each token
    /// where they agree, against following a stream whose changes leave nothing to take (npm:
    /// 167 changes in a 190 KB tar, 94% deflated, as long as deflating all of it).
    #[must_use]
    /// Of `plain`'s bytes `from..to` (a part, for threads: a stretch across its ends counts as
    /// two).
    pub fn followable(&self, plain: &[u8], from: usize, to: usize) -> usize {
        // In 64 bits: 128 times a 32 MiB base is 2^32.
        let rejoin = AGREE as u64 * self.plain.len() as u64 / self.tokens.len().max(1) as u64;
        let rejoin = usize::try_from(rejoin).unwrap_or(usize::MAX).saturating_add(AHEAD);
        let to = to.min(plain.len());
        let (mut total, mut p, mut done) = (0, from.max(KEY), from);
        // `p + KEY <= to`, for any `from`.
        while p <= to.saturating_sub(KEY) {
            let Some(j) = self.lookup(plain, p) else {
                p += PROBE_STEP;
                continue;
            };
            let q = self.starts[j] as usize;
            if q < KEY || self.plain.get(q - KEY..q + KEY) != Some(&plain[p - KEY..p + KEY]) {
                p += PROBE_STEP;
                continue;
            }
            let start = p - common_back(&plain[done..p], &self.plain[..q], p - done);
            let end = p + common_front(&plain[p..to], &self.plain[q..]);
            total += self.takes(plain, start, (q - (p - start), q + (end - p)), rejoin);
            done = end;
            p = end + 1;
        }
        total
    }

    /// Bytes of the base's tokens in its text `lo..hi`, the same as `plain` from `at` on, that
    /// following takes: not a copy from before `lo` whose source is not the same text in
    /// `plain` (the window back differs there), nor the `rejoin` bytes after its start and
    /// after each such copy.
    fn takes(&self, plain: &[u8], at: usize, (lo, hi): (usize, usize), rejoin: usize) -> usize {
        let mut j = self.starts.partition_point(|&s| (s as usize) < lo.saturating_add(rejoin));
        let mut taken = 0;
        while let (Some(&v), Some(&pos)) = (self.tokens.get(j), self.starts.get(j)) {
            let (pos, len) = (pos as usize, packed_len(v));
            if pos + len + AHEAD > hi {
                break;
            }
            if let (0, Token::Copy { dist, .. }) = (v & STORED, unpack(v)) {
                let (dist, x) = (usize::from(dist), at + (pos - lo));
                let same = x >= dist && pos >= dist && plain.get(x - dist..x - dist + len) == self.plain.get(pos - dist..pos - dist + len);
                if pos < lo + dist && !same {
                    j = self.starts.partition_point(|&s| (s as usize) < pos.saturating_add(rejoin));
                    continue;
                }
            }
            taken += len;
            j += 1;
        }
        taken
    }

    /// The base's token after a copy whose start has the bytes around `at` of `plain` and
    /// whose [`AGREE`] tokens before are `last`.
    fn find(&self, plain: &[u8], at: usize, last: &[Token]) -> Option<usize> {
        let j = self.lookup(plain, at)?;
        let q = self.starts[j] as usize;
        let before = &self.tokens[j - AGREE..j];
        (self.plain.get(q - KEY..q + KEY)? == &plain[at - KEY..at + KEY]
            && before.iter().all(|&v| v & STORED == 0)
            && before.iter().zip(last).all(|(&v, &t)| unpack(v) == t))
        .then_some(j)
    }
}

/// How many bytes `left` and `right` start with alike.
fn common_front(left: &[u8], right: &[u8]) -> usize {
    let max = left.len().min(right.len());
    let mut same = 0;
    for (x, y) in left[..max].as_chunks::<8>().0.iter().zip(right[..max].as_chunks::<8>().0) {
        let (x, y) = (u64::from_le_bytes(*x), u64::from_le_bytes(*y));
        if x != y {
            return same + ((x ^ y).trailing_zeros() / 8) as usize;
        }
        same += 8;
    }
    same + left[same..max].iter().zip(&right[same..max]).take_while(|(x, y)| x == y).count()
}

/// How many bytes `left` and `right` end with alike, at most `max`.
fn common_back(left: &[u8], right: &[u8], max: usize) -> usize {
    let max = max.min(left.len()).min(right.len());
    let (left, right) = (&left[left.len() - max..], &right[right.len() - max..]);
    let mut same = 0;
    for (x, y) in left.rchunks_exact(8).zip(right.rchunks_exact(8)) {
        let (x, y) = (u64::from_le_bytes(x.try_into().unwrap_or([0; 8])), u64::from_le_bytes(y.try_into().unwrap_or([0; 8])));
        if x != y {
            return same + ((x ^ y).leading_zeros() / 8) as usize;
        }
        same += 8;
    }
    let rest = max - same;
    same + left[..rest].iter().rev().zip(right[..rest].iter().rev()).take_while(|(x, y)| x == y).count()
}

/// The parse of `plain` from `at` on with the window one deflate of all of it holds there
/// (fresh: at the start or after a copy), its tokens kept in a record.
fn resume(plain: &[u8], s: Settings, at: usize) -> Deflater<'_> {
    let w = 1usize << s.window_bits;
    let mut d = Deflater::new(&plain[at..], s, None);
    if at > 0 {
        let lo = at.saturating_sub(w);
        d.set_dictionary(&plain[lo..at], true);
        d.origin = lo;
    }
    d.rec = Some(Rec::new(at, false));
    d.rsync = None;
    d
}

/// The stream's tokens by their plain position (the encoder's check), from some position on;
/// in a stored block's text any token may be the stream's (its tokens are not known: the
/// bytes are compared at the end).
struct Check<'c> {
    blocks: &'c [Block],
    tokens: &'c [Token],
    block: usize,
    next: usize,
    pos: usize,
}

impl<'c> Check<'c> {
    fn new(stream: &'c Stream, at: usize) -> Self {
        let block = stream.blocks.partition_point(|b| b.plain.end <= at);
        let mut c = Self { blocks: &stream.blocks, tokens: &stream.tokens, block, next: 0, pos: 0 };
        c.enter();
        c
    }

    fn enter(&mut self) {
        if let Some(b) = self.blocks.get(self.block) {
            (self.next, self.pos) = (b.tokens.start, b.plain.start);
        }
    }

    /// Whether `t` at `at` (at or after the positions asked about before) may be the
    /// stream's token.
    fn agrees(&mut self, at: usize, t: Token) -> bool {
        while self.blocks.get(self.block).is_some_and(|b| b.plain.end <= at) {
            self.block += 1;
            self.enter();
        }
        let Some(b) = self.blocks.get(self.block) else { return false };
        if matches!(b.coding, Coding::Stored { .. }) {
            return true;
        }
        while self.pos < at && self.next < b.tokens.end {
            self.pos += token_len(self.tokens[self.next]);
            self.next += 1;
        }
        if self.pos != at || self.tokens.get(self.next) != Some(&t) {
            return false;
        }
        self.next += 1;
        self.pos += token_len(t);
        true
    }

    /// Where it is, to go back to ([`Check::back`]).
    const fn mark(&self) -> (usize, usize, usize) {
        (self.block, self.next, self.pos)
    }

    fn back(&mut self, (block, next, pos): (usize, usize, usize)) {
        (self.block, self.next, self.pos) = (block, next, pos);
    }
}

/// What [`follow_tokens`] made.
#[derive(Debug)]
pub struct Followed {
    /// The stream's tokens.
    pub tokens: Vec<Token>,
    /// The exceptions: plain positions (in order) where the base's token was not taken.
    pub exceptions: Vec<u32>,
    /// Plain bytes deflated here (the rest are the base's tokens).
    pub deflated: usize,
    /// Match candidates the parses tried ([`chain_steps`](super::chain_steps)), on every piece.
    pub steps: u64,
}

/// A piece's work ([`follow_part`]): its tokens from its start, the ends of its copies in its
/// first [`RECORD`] bytes (position, tokens before), its parse where it stopped, whether that
/// is the end, the exceptions it met (or found), how much it deflated, and the match
/// candidates of its parses before the runner's.
pub(super) struct Part<'a> {
    start: usize,
    tokens: Vec<Token>,
    fresh: Vec<(u32, u32)>,
    runner: Deflater<'a>,
    ended: bool,
    exceptions: Vec<u32>,
    deflated: usize,
    steps: u64,
}

impl Part<'_> {
    /// Notes the ends of the copies after `made` tokens, from `at`.
    #[allow(clippy::cast_possible_truncation)]
    #[allow(clippy::disallowed_methods)] // a part's tokens, fresh copies and exceptions: one part of a stream held at most
    fn note(&mut self, mut at: usize, made: usize) {
        let record = self.start + RECORD;
        for (i, &t) in self.tokens[made..].iter().enumerate() {
            at += token_len(t);
            if at >= record {
                break;
            }
            if matches!(t, Token::Copy { .. }) {
                self.fresh.push((at as u32, (made + i + 1) as u32));
            }
        }
    }

    /// The tokens the runner made since they were last taken, from `at`.
    #[allow(clippy::disallowed_methods)] // a part's tokens, fresh copies and exceptions: one part of a stream held at most
    fn take_own(&mut self, at: usize) {
        let made = self.tokens.len();
        self.tokens.extend_from_slice(&take(&mut self.runner));
        self.note(at, made);
    }
}

/// The piece of `plain` from `start` to `stop` followed: from a fresh start there, up to the
/// first step at or after `stop`; with `check` (the stream) finding the exceptions, else not
/// taking the base's tokens at `exceptions` (those of this piece, in order).
#[allow(clippy::disallowed_methods)] // a part's tokens, fresh copies and exceptions: one part of a stream held at most
fn follow_part<'a, const COUNT: bool>(plain: &'a [u8], s: Settings, base: &Following<'_>, (start, stop): (usize, usize), check: Option<&Stream>, exceptions: &[u32]) -> Part<'a> {
    let w = 1usize << s.window_bits;
    let mut check = check.map(|c| Check::new(c, start));
    let mut next_exception = exceptions.iter().map(|&e| e as usize).peekable();
    #[allow(clippy::cast_possible_truncation)]
    let mut part = Part { start, tokens: Vec::new(), fresh: vec![(start as u32, 0)], runner: resume(plain, s, start), ended: false, exceptions: Vec::new(), deflated: 0, steps: 0 };
    let (mut from, mut own_from) = (start, start);
    // No join is tried before this position (a change, or an exception, is not passed yet).
    let mut try_from = start;
    let mut compared = Compared::default();
    loop {
        let at = part.runner.origin + part.runner.strstart;
        if at >= stop {
            break;
        }
        if at < try_from {
            part.runner.stop = try_from.min(stop);
        } else {
            let made = part.runner.rec.as_ref().map_or(&[][..], |r| &r.tokens[..]);
            if part.runner.lazy_state() == FRESH
                && made.len() >= AGREE
                && let Some(j) = base.find(plain, at, &made[made.len() - AGREE..])
            {
                part.take_own(own_from);
                part.deflated += at - from;
                // Where the text has been the base's from (a window back at most).
                let q = base.starts[j] as usize;
                let agreed = at - common_back(&plain[..at], &base.plain[..q], w);
                let next = if check.is_some() { None } else { next_exception.peek().copied() };
                let made = part.tokens.len();
                let (end, next_try, wrong) = follow(plain, base, j, (at, agreed, stop), &mut part.tokens, (check.as_mut(), next), &mut compared);
                part.note(at, made);
                if let Some(y) = wrong {
                    #[allow(clippy::cast_possible_truncation)]
                    part.exceptions.push(y as u32);
                    next_exception.next();
                }
                if end > at + w {
                    part.steps += part.runner.steps;
                    part.runner = resume(plain, s, end);
                } else if end > at {
                    part.runner.skip_to(end);
                }
                (from, own_from) = (end, end);
                try_from = next_try.max(at + 1);
                continue;
            }
            part.runner.stop = at + 1;
        }
        if part.runner.slow_until_counting::<COUNT>() {
            part.ended = true;
            break;
        }
    }
    part.take_own(own_from);
    part.deflated += (part.runner.origin + part.runner.strstart).max(from) - from;
    part
}

/// The base's tokens from token `first` on, at `at` of `plain`, pushed to `tokens` while they
/// start before `stop`, the text their steps read ahead is the base's, their copies are from
/// where it has been (from `agreed`) or from the same bytes as the base's, and they are the
/// stream's (`check`) or the next exception (`exception`) is not reached, up to the end of the
/// last copy: where they end, where a join may next be tried, and the exception if one
/// stopped them. What is compared ahead is kept in `compared` for the next join on the same
/// diagonal.
#[allow(clippy::disallowed_methods)] // a part's tokens, fresh copies and exceptions: one part of a stream held at most
fn follow(plain: &[u8], base: &Following<'_>, first: usize, (at, agreed, stop): (usize, usize, usize), tokens: &mut Vec<Token>, (mut check, exception): (Option<&mut Check<'_>>, Option<usize>), compared: &mut Compared) -> (usize, usize, Option<usize>) {
    let base_at = base.starts[first] as usize;
    let (text, end) = (base.plain, plain.len());
    let diagonal = base_at.wrapping_sub(at);
    if compared.diagonal != diagonal || compared.from > at || compared.same < at {
        *compared = Compared { diagonal, from: at, same: at, differs: usize::MAX };
    }
    let start = tokens.len();
    // plain[at..same] is text[base_at..base_at + same - at].
    let mut same = at;
    let mut differs = false;
    let mut pos = at;
    let mut last = (start, at);
    let mut mark = check.as_deref().map(Check::mark);
    let mut wrong = None;
    for &v in &base.tokens[first..] {
        if v & STORED != 0 || pos >= stop {
            break;
        }
        let need = pos + packed_len(v) + AHEAD;
        while same < need && !differs {
            let from = base_at + same - at;
            let len = CHUNK.min(end - same).min(text.len() - from);
            let m = compared.common(plain, text, (same, from, len));
            same += m;
            differs = m < len || len == 0;
        }
        if same < need {
            break;
        }
        let t = unpack(v);
        // A copy from before where the text has been the base's is followed only if its
        // source is the same as the base's (an edit of the same length before it).
        // (A copy from before the start never is: wrapped, the difference was never below.)
        if let Token::Copy { len, dist } = t
            && pos.checked_sub(usize::from(dist)).is_some_and(|from| from < agreed)
        {
            let (from, len) = (pos - usize::from(dist), usize::from(len));
            let base_from = (base_at + pos - at).checked_sub(usize::from(dist));
            if base_from.is_none_or(|f| plain[from..from + len] != text[f..f + len]) {
                break;
            }
        }
        let is_wrong = match check.as_deref_mut() {
            Some(c) => !c.agrees(pos, t),
            None => exception == Some(pos),
        };
        if is_wrong {
            wrong = Some(pos);
            break;
        }
        tokens.push(t);
        pos += packed_len(v);
        if v & COPY != 0 {
            last = (tokens.len(), pos);
            mark = check.as_deref().map(Check::mark);
        }
    }
    tokens.truncate(last.0);
    // The literals after the last copy are the parse's to make again.
    if let (Some(c), Some(m)) = (check, mark) {
        c.back(m);
    }
    let next_try = match wrong {
        Some(y) => y + 1,
        None if differs => same,
        None => pos,
    };
    (last.1, next_try.max(last.1), wrong)
}

/// What [`follow`] compared of `plain` and the base's text on one diagonal (the base's position
/// less the plain's): from `from` the same to `same` and, if found, differing at `differs`.
/// Each follow compared a chunk ahead again from where it joined: with a join tried at each byte
/// (an exception at each), 4,096 bytes compared a byte (C25, sweep W158).
#[derive(Default)]
struct Compared {
    diagonal: usize,
    from: usize,
    same: usize,
    differs: usize,
}

impl Compared {
    /// The bytes of `plain` from `at` (`len` of them) the same as the base's `text` from
    /// `base_at`, as `common` counts them, from what is known first.
    #[inline(never)]
    fn common(&mut self, plain: &[u8], text: &[u8], (at, base_at, len): (usize, usize, usize)) -> usize {
        if self.differs < at + len {
            return self.differs - at;
        }
        // The same from `from` to `same`, which is `at` or past it.
        let known = self.same.min(at + len);
        #[cfg(test)]
        tests::COMPARED.fetch_add(at + len - known, core::sync::atomic::Ordering::Relaxed);
        let m = known - at + common(&plain[known..at + len], &text[base_at + known - at..base_at + len]);
        if m < len {
            self.differs = at + m;
        }
        self.same = self.same.max(at + m);
        m
    }
}

/// The size of the pieces of a text of `len` bytes.
const fn piece_size(len: usize) -> usize {
    let p = len.div_ceil(PIECES);
    if p > PIECE_MIN { p } else { PIECE_MIN }
}

/// The tokens of zlib's deflate of `plain` with `s` (lazy matching only) following `base`'s
/// parse, not taking its tokens at `exceptions`. With `check`, the stream inflated with its
/// tokens, the exceptions are found instead (`exceptions` is then not read): wherever the
/// base's token is not the stream's (in the parse of the piece that met it). The pieces are
/// followed by `map(n, f)`, which must return `f(0)`, …, `f(n - 1)` in order (on any
/// threads): the same tokens on any. `None` for settings without lazy matching, a text of 4
/// GiB or more, exceptions a decoder did not meet, or a `check` whose blocks do not take its
/// tokens in order, each once.
pub fn follow_tokens<'a, M>(plain: &'a [u8], s: Settings, base: &Following<'_>, check: Option<&Stream>, exceptions: &[u32], map: M) -> Option<Followed>
where
    M: Fn(usize, &(dyn Fn(usize) -> Piece<'a> + Sync)) -> Vec<Piece<'a>>,
{
    // A check (a caller's stream: every field is public) whose blocks do not take its tokens in
    // order is refused, not indexed past.
    if check.is_some_and(|c| !crate::inflate::tokens_in_order(c)) {
        return None;
    }
    follow_in_windows::<true, M>(plain, s, base, (check, exceptions), usize::MAX, map)
}

/// [`follow_tokens`] with at most `width` pieces followed at a time, each window joined before
/// the next is followed: a piece holds about 0.5 MB besides its tokens (its parse's window,
/// hash chains and records), and all of a large stream's [`PIECES`] at once took 35 MB of a
/// 33 MB text's 185 MB at the peak, also on one thread. The tokens are the same for any width.
fn follow_in_windows<'a, const COUNT: bool, M>(plain: &'a [u8], s: Settings, base: &Following<'_>, (check, exceptions): (Option<&Stream>, &[u32]), width: usize, map: M) -> Option<Followed>
where
    M: Fn(usize, &(dyn Fn(usize) -> Piece<'a> + Sync)) -> Vec<Piece<'a>>,
{
    if !s.valid() || !lazy(s) || u32::try_from(plain.len()).is_err() {
        return None;
    }
    let n = plain.len();
    let piece = piece_size(n);
    let count = n.div_ceil(piece).max(1);
    let range = |k: usize| (k * piece, if k + 1 < count { (k + 1) * piece } else { usize::MAX });
    let own_exceptions = |k: usize| {
        let (lo, hi) = range(k);
        let from = exceptions.partition_point(|&e| (e as usize) < lo);
        let to = exceptions.partition_point(|&e| (e as usize) < hi);
        &exceptions[from..to]
    };
    let part = |k: usize| Piece::follow(Box::new(follow_part::<COUNT>(plain, s, base, range(k), check, own_exceptions(k))));
    let width = width.clamp(1, count);
    let mut parts = map(width, &part).into_iter().map(Piece::part);
    let mut first = *parts.next()?;
    let (mut tokens, mut found, mut deflated) = (core::mem::take(&mut first.tokens), core::mem::take(&mut first.exceptions), first.deflated);
    let mut steps = first.steps;
    let (mut runner, mut ended) = (first.runner, first.ended);
    for k in 1..count {
        if k % width == 0 {
            parts = map(width.min(count - k), &|j| part(k + j)).into_iter().map(Piece::part);
        }
        let mut next = *parts.next()?;
        crate::make_room(&mut found, next.exceptions.len())?;
        #[allow(clippy::disallowed_methods)] // within the room `make_room` made just before
        found.append(&mut next.exceptions);
        steps += next.steps;
        // The parse so far, a step at a time from the cut, until it is at the end of a copy
        // where the piece's is.
        let mut joined = None;
        let from = runner.origin + runner.strstart;
        while !ended {
            let at = runner.origin + runner.strstart;
            if at >= next.start + RECORD {
                break;
            }
            if runner.lazy_state() == FRESH
                && let Ok(i) = next.fresh.binary_search_by_key(&at, |f| f.0 as usize)
            {
                joined = Some(next.fresh[i].1 as usize);
                break;
            }
            runner.stop = at + 1;
            ended = runner.slow_until_counting::<COUNT>();
        }
        join(&mut tokens, &take(&mut runner))?;
        if let Some(made) = joined {
            deflated += runner.origin + runner.strstart - from + next.deflated;
            join(&mut tokens, &next.tokens[made..])?;
            steps += runner.steps;
            (runner, ended) = (next.runner, next.ended);
            continue;
        }
        steps += next.runner.steps;
        // No join: the parse runs through the piece itself.
        if !ended {
            runner.stop = range(k).1;
            ended = runner.slow_until_counting::<COUNT>();
            join(&mut tokens, &take(&mut runner))?;
        }
        deflated += (runner.origin + runner.strstart).min(n) - from;
    }
    if !ended {
        let from = runner.origin + runner.strstart;
        runner.stop = usize::MAX;
        runner.slow_until_counting::<COUNT>();
        deflated += n - from.min(n);
    }
    join(&mut tokens, &take(&mut runner))?;
    steps += runner.steps;
    if runner.match_available {
        join(&mut tokens, &[Token::Literal(runner.window[(runner.strstart - 1) & (POS - 1)])])?;
    }
    if check.is_none() && found != exceptions {
        return None;
    }
    Some(Followed { tokens, exceptions: found, deflated, steps })
}

/// [`follow_tokens`]' stream (decoder side: no `check`), its pieces followed at most `width` at
/// a time (the same bytes for any; twice the threads `map` runs on keeps them busy): blocks and
/// their codings made by `map` as in [`deflate_parallel`](super::deflate_parallel), or with
/// `serial` (`map` runs on one thread) in one pass; `None` also for a stream of more than
/// `max_out` bytes.
pub fn deflate_following<'a, M>(
    plain: &'a [u8],
    s: Settings,
    (base, exceptions): (&Following<'_>, &[u32]),
    (width, serial, max_out): (usize, bool, usize),
    map: M,
) -> Option<Vec<u8>>
where
    M: Fn(usize, &(dyn Fn(usize) -> Piece<'a> + Sync)) -> Vec<Piece<'a>>,
{
    let followed = follow_in_windows::<false, _>(plain, s, base, (None, exceptions), width, &map)?;
    let out = write(plain, s, &followed.tokens, (serial, max_out), &map);
    (out.len() <= max_out).then_some(out)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::inflate::inflate_packed;
    use crate::zlib::{Strategy, Tool, deflate};

    /// Bytes [`follow`] compares (with its memo, those it does not know yet).
    pub(super) static COMPARED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

    /// Joins tried at each token, each stopped at once (an exception there, as a decoder's delta
    /// may name), compare each byte about once: each compared a chunk of 4,096 bytes ahead again
    /// (C25, sweep W158). What each gives is as without what the others compared.
    #[test]
    fn joins_tried_at_each_token_compare_each_byte_about_once() {
        let mut r = 0x9e37_79b9_7f4a_7c15u64;
        let mut text = Vec::new();
        while text.len() < 200_000 {
            r ^= r << 13;
            r ^= r >> 7;
            r ^= r << 17;
            text.extend_from_slice(["lorem ", "ipsum ", "dolor ", "sit ", "amet, ", "elit "][(r % 6) as usize].as_bytes());
        }
        let s = Settings { level: 6, mem_level: 8, window_bits: 15, strategy: Strategy::Default, tool: Tool::Zlib };
        let base = Following::new(&text, inflate_packed(&deflate(&text, s), 1 << 23).expect("own stream")).expect("its tokens");
        COMPARED.store(0, core::sync::atomic::Ordering::Relaxed);
        let mut shared = Compared::default();
        for j in AGREE..base.starts.len() - 1 {
            let at = base.starts[j] as usize;
            let mut tokens = Vec::new();
            let memo = &mut shared;
            let got = follow(&text, &base, j, (at, 0, text.len()), &mut tokens, (None, Some(at)), memo);
            let mut alone = Compared::default();
            let before = COMPARED.load(core::sync::atomic::Ordering::Relaxed);
            assert_eq!(got, follow(&text, &base, j, (at, 0, text.len()), &mut Vec::new(), (None, Some(at)), &mut alone), "{at}");
            COMPARED.store(before, core::sync::atomic::Ordering::Relaxed);
        }
        let compared = COMPARED.load(core::sync::atomic::Ordering::Relaxed);
        assert!(compared <= 2 * text.len(), "{compared} bytes compared for {}", text.len());
    }
}
