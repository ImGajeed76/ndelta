//! zlib's lazy matching (levels 4–9) in pieces that can run on several threads, giving the
//! same bytes as one [`deflate`](super::deflate) call.
//!
//! At these levels every position goes into the hash chains, whatever the parse, so the
//! chains at a position depend on the input alone: a piece that starts with the 32 KiB
//! before it as a preset dictionary sees the candidates zlib sees there (older ones are out
//! of reach either way). What the cut cannot know is lazy matching's state (a waiting
//! literal, the match found one position before). So each piece records that state at the
//! positions after its start, and the parse coming from before runs on past the cut until
//! it reaches a position where its state equals the piece's: from there both make the same
//! tokens. The blocks depend on the tokens alone and are written afterwards: where each ends
//! and whether it may be stored in one walk over the tokens, then their trees and bits in
//! groups (on the threads too), then each group from its bit offset (the same threads).

use alloc::vec;
use alloc::vec::Vec;

use core::ops::Range;

use super::{Deflater, MIN_LOOKAHEAD, POS, Rsync, Settings, Strategy, Tool};
use crate::inflate::Token;
use crate::trees::{BitWriter, Blocks, Choice, dist_code, gzip_stop};

/// Positions after a piece's start at which it records its state for the join.
const RECORD: usize = 1 << 16;
/// No step started at this position.
const NONE: u32 = u32::MAX;

/// The tokens of a piece and, for the first [`RECORD`] positions after its start, the lazy
/// state at each step that started there and the tokens made before it.
pub(super) struct Rec {
    pub(super) tokens: Vec<Token>,
    start: usize,
    states: Vec<u32>,
    made: Vec<u32>,
}

impl Rec {
    #[allow(clippy::disallowed_methods)] // `RECORD` (2^16) states, a constant
    pub(super) fn new(start: usize, record: bool) -> Self {
        let n = if record { RECORD } else { 0 };
        Self { tokens: Vec::new(), start, states: vec![NONE; n], made: vec![0; n] }
    }

    /// Notes the step at `at` with lazy state `state` after `made` tokens.
    #[inline]
    pub(super) fn note(&mut self, at: usize, state: u32, made: usize) {
        if let Some(k) = at.checked_sub(self.start).filter(|&k| k < self.states.len()) {
            self.states[k] = state;
            #[allow(clippy::cast_possible_truncation)]
            {
                self.made[k] = made as u32;
            }
        }
    }

    /// The tokens made before the step at `at`, if one started there in `state`.
    fn joins(&self, at: usize, state: u32) -> Option<usize> {
        let k = at.checked_sub(self.start).filter(|&k| k < self.states.len())?;
        (self.states[k] == state).then(|| self.made[k] as usize)
    }
}

/// A piece of [`deflate_parallel`]'s work: a piece's deflate, stopped at the next piece's
/// start, or a group of its blocks' codings or bytes; or a piece of [`follow_tokens`]'.
///
/// [`follow_tokens`]: super::follow_tokens
pub struct Piece<'a>(Work<'a>);

impl core::fmt::Debug for Piece<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Piece").finish_non_exhaustive()
    }
}

enum Work<'a> {
    Parse { d: alloc::boxed::Box<Deflater<'a>>, ended: bool },
    Follow(alloc::boxed::Box<super::follow::Part<'a>>),
    Choices(Vec<Choice>),
    Coded(Vec<u8>),
}

impl<'a> Piece<'a> {
    fn parse(self) -> (Deflater<'a>, bool) {
        match self.0 {
            Work::Parse { d, ended } => (*d, ended),
            _ => unreachable!("a parse"),
        }
    }

    pub(super) const fn follow(part: alloc::boxed::Box<super::follow::Part<'a>>) -> Self {
        Self(Work::Follow(part))
    }

    pub(super) fn part(self) -> alloc::boxed::Box<super::follow::Part<'a>> {
        match self.0 {
            Work::Follow(p) => p,
            _ => unreachable!("a followed piece"),
        }
    }

    fn choices(self) -> Vec<Choice> {
        match self.0 {
            Work::Choices(c) => c,
            _ => unreachable!("choices"),
        }
    }

    fn coded(self) -> Vec<u8> {
        match self.0 {
            Work::Coded(c) => c,
            _ => unreachable!("bytes"),
        }
    }
}

/// Whether `settings` deflate with lazy matching (what [`deflate_parallel`] splits).
pub(super) fn lazy(settings: Settings) -> bool {
    settings.level >= 4 && !matches!(settings.strategy, Strategy::HuffmanOnly | Strategy::Rle)
}

/// Whether [`deflate_parallel`] cuts `len` plain bytes into pieces of `piece`.
pub(super) fn splits(settings: Settings, len: usize, piece: usize) -> bool {
    lazy(settings) && len / 2 >= piece.max(1 << settings.window_bits)
}

/// [`deflate`](super::deflate) of `plain` in pieces of `piece` bytes: `map(n, f)` must return
/// `f(0)`, …, `f(n - 1)` in order (on any threads). The bytes are the same for any piece size;
/// settings without lazy matching and short input take one piece.
///
/// # Panics
/// If the settings are out of range, `map` returns other than `n` pieces, or the stream cannot
/// be held (past what a `Vec` holds, or memory).
pub fn deflate_parallel<'a, M>(plain: &'a [u8], settings: Settings, piece: usize, map: M) -> Vec<u8>
where
    M: Fn(usize, &(dyn Fn(usize) -> Piece<'a> + Sync)) -> Vec<Piece<'a>>,
{
    deflate_parallel_within(plain, settings, piece, map).expect("deflate stream past what memory or a Vec holds")
}

/// [`deflate_parallel`], `None` where the stream's tokens cannot be held (past what a `Vec`
/// holds, or memory): what a decoder rebuilding a stream calls (on 32-bit targets, unlimited and
/// on two threads, a stream of 343 MiB and more panicked there; C20 sweep N9).
///
/// # Panics
/// If the settings are out of range, or `map` returns other than `n` pieces.
pub fn deflate_parallel_within<'a, M>(plain: &'a [u8], settings: Settings, piece: usize, map: M) -> Option<Vec<u8>>
where
    M: Fn(usize, &(dyn Fn(usize) -> Piece<'a> + Sync)) -> Vec<Piece<'a>>,
{
    joined_within(plain, settings, piece, map).map(|j| j.0)
}

/// [`joined_within`] where the stream can be held.
#[cfg(test)]
fn joined<'a, M>(plain: &'a [u8], settings: Settings, piece: usize, map: M) -> (Vec<u8>, usize)
where
    M: Fn(usize, &(dyn Fn(usize) -> Piece<'a> + Sync)) -> Vec<Piece<'a>>,
{
    joined_within(plain, settings, piece, map).expect("held")
}

/// [`deflate_parallel_within`], and how many pieces the parse joined (the others it ran through).
fn joined_within<'a, M>(plain: &'a [u8], settings: Settings, piece: usize, map: M) -> Option<(Vec<u8>, usize)>
where
    M: Fn(usize, &(dyn Fn(usize) -> Piece<'a> + Sync)) -> Vec<Piece<'a>>,
{
    assert!(settings.valid(), "settings out of range");
    let w = 1usize << settings.window_bits;
    if !splits(settings, plain.len(), piece) {
        return Some((super::deflate(plain, settings), 0));
    }
    let piece = piece.max(w);
    let n = plain.len().div_ceil(piece);
    let start = |k: usize| {
        let at = k * piece;
        let mut d = Deflater::new(&plain[at..], settings, None);
        if k > 0 {
            d.set_dictionary(&plain[at - w..at], true);
            d.origin = at - w;
        }
        d.rec = Some(Rec::new(at, k > 0));
        // Pieces only make tokens; `plan` finds the blocks.
        d.rsync = None;
        d.stop = if k + 1 < n { at + piece } else { usize::MAX };
        let ended = d.slow_until();
        Piece(Work::Parse { d: alloc::boxed::Box::new(d), ended })
    };
    let pieces = map(n, &start);
    assert_eq!(pieces.len(), n, "one piece for each start");
    let mut pieces = pieces.into_iter();
    let Some((mut runner, mut ended)) = pieces.next().map(Piece::parse) else {
        unreachable!("at least two pieces")
    };
    let mut tokens = take(&mut runner);
    let mut joins = 0;
    for next in pieces {
        let next = next.parse();
        let start = next.0.rec.as_ref().map_or(0, |r| r.start);
        // The parse so far, one step at a time from the cut, until its state is the piece's.
        let mut joined = None;
        while !ended {
            let at = runner.origin + runner.strstart;
            if at >= start + RECORD.min(piece) {
                break;
            }
            if let Some(made) = next.0.rec.as_ref().and_then(|r| r.joins(at, runner.lazy_state())) {
                joined = Some(made);
                break;
            }
            runner.stop = at + 1;
            ended = runner.slow_until();
            join(&mut tokens, &take(&mut runner))?;
        }
        match joined {
            Some(made) => {
                joins += 1;
                let (mut d, e) = next;
                let theirs = take(&mut d);
                join(&mut tokens, &theirs[made..])?;
                (runner, ended) = (d, e);
            }
            None => {
                // No join within the records: the parse runs through the piece itself.
                if !ended {
                    runner.stop = next.0.stop;
                    ended = runner.slow_until();
                    join(&mut tokens, &take(&mut runner))?;
                }
            }
        }
    }
    if !ended {
        runner.stop = usize::MAX;
        runner.slow_until();
        join(&mut tokens, &take(&mut runner))?;
    }
    if runner.match_available {
        join(&mut tokens, &[Token::Literal(runner.window[(runner.strstart - 1) & (POS - 1)])])?;
    }
    Some((write(plain, settings, &tokens, (false, usize::MAX), &map), joins))
}

/// The tokens a piece made so far, taken out of it.
pub(super) fn take(d: &mut Deflater<'_>) -> Vec<Token> {
    d.rec.as_mut().map_or_else(Vec::new, |r| core::mem::take(&mut r.tokens))
}

/// Appends `more` to a stream's joined `tokens`, growing them as the append does, else by half
/// ([`crate::make_room`]): grown by doubling, a stream's tokens on 32-bit targets asked for more
/// than a `Vec` holds where the next doubling passed 2 GiB, from 179 million tokens (6 bytes
/// each) on (council round 13 sweep); `None` where they cannot grow.
#[allow(clippy::disallowed_methods)] // within the room `make_room` made just before
pub(super) fn join(tokens: &mut Vec<Token>, more: &[Token]) -> Option<()> {
    crate::make_room(tokens, more.len())?;
    tokens.extend_from_slice(more);
    Some(())
}

/// Where a block's tokens and plain text end, and whether it may be stored (its start still
/// in the window).
#[derive(Clone, Copy)]
struct Planned {
    tokens: usize,
    plain: usize,
    stored: bool,
    /// Padded after it as GNU gzip does at a `--rsyncable` sync point.
    pad: bool,
}

/// The blocks zlib writes for lazy matching's `tokens` of `plain`. A block ends where the
/// symbol buffer fills; it may be stored only while its start is still in the window, which
/// depends on when the window slid: at the first step whose lookahead is short once the
/// position is `w + max_dist` into the window. Steps start at every position but inside
/// matches, and each token is written by the step after its first position, but a literal at
/// the last position, which the end writes (whether the block is full is not asked then). GNU
/// gzip's blocks also end where `gzip_stop` says, counting the plain bytes up to one past the
/// symbol, and with `--rsyncable` after the symbol that holds a sync point.
#[allow(clippy::disallowed_methods)] // one a planned block, a token at most (the tokens held, 6 bytes each): a block holds 2^(mem_level+6)-1 symbols but at gzip's ends and --rsyncable sync points, and ndelta writes streams with more than one a 64 bytes in one pass (C24: a block of 24 bytes a token was 4 times the tokens)
fn plan(plain: &[u8], s: Settings, tokens: &[Token]) -> Vec<Planned> {
    let mut out = Vec::with_capacity(tokens.len() / ((1usize << (s.mem_level + 6)) - 1) + 1);
    out.extend(Plan::new(plain, s, tokens));
    out
}

/// [`plan`]'s blocks one at a time, as they are found.
struct Plan<'p> {
    plain: &'p [u8],
    tokens: &'p [Token],
    /// The window, the farthest match distance, the symbols that fill a block.
    w: usize,
    max_dist: usize,
    full: usize,
    /// Slides so far, the end of the input read into the window, the block's start.
    slides: usize,
    read: usize,
    block_start: usize,
    gzip_ends: bool,
    rsync: Option<Rsync>,
    symbols: usize,
    dist_freq: [u32; 30],
    /// The next token, the plain text before it, and whether the one before was a match.
    k: usize,
    at: usize,
    after_match: bool,
    done: bool,
}

impl<'p> Plan<'p> {
    fn new(plain: &'p [u8], s: Settings, tokens: &'p [Token]) -> Self {
        let w = 1usize << s.window_bits;
        Self {
            plain,
            tokens,
            w,
            max_dist: w - MIN_LOOKAHEAD,
            full: (1usize << (s.mem_level + 6)) - 1,
            slides: 0,
            read: 0,
            block_start: 0,
            gzip_ends: matches!(s.tool, Tool::Gzip | Tool::GzipRsyncable | Tool::GzipRsyncable8K) && s.level > 2,
            rsync: Rsync::of(s.tool),
            symbols: 0,
            dist_freq: [0; 30],
            k: 0,
            at: 0,
            after_match: true,
            done: false,
        }
    }
}

impl Iterator for Plan<'_> {
    type Item = Planned;

    fn next(&mut self) -> Option<Planned> {
        if self.done {
            return None;
        }
        // The state in locals while the tokens of a block are run through (a token at a time:
        // through the fields it took 1.6% more of a decode rebuilding zip entries).
        let (plain, tokens, w, max_dist, full, gzip_ends) = (self.plain, self.tokens, self.w, self.max_dist, self.full, self.gzip_ends);
        let n = plain.len();
        let (mut slides, mut read, mut block_start, mut symbols) = (self.slides, self.read, self.block_start, self.symbols);
        let (mut k, mut at, mut after_match) = (self.k, self.at, self.after_match);
        let step = |at: usize, slides: &mut usize, read: &mut usize| {
            if *read - at < MIN_LOOKAHEAD {
                if at - *slides * w >= w + max_dist {
                    *slides += 1;
                }
                *read = n.min(*slides * w + 2 * w);
            }
        };
        let mut block = None;
        while let Some(&t) = tokens.get(k) {
            k += 1;
            if after_match {
                step(at, &mut slides, &mut read);
            }
            step(at + 1, &mut slides, &mut read);
            let len = match t {
                Token::Literal(_) => 1,
                Token::Copy { len, dist } => {
                    if gzip_ends {
                        self.dist_freq[dist_code(usize::from(dist) - 1)] += 1;
                    }
                    usize::from(len)
                }
            };
            symbols += 1;
            let gzip_end = gzip_ends && gzip_stop(symbols, &self.dist_freq, at + 1 - block_start);
            if let Some(r) = &mut self.rsync {
                r.roll(plain, at, at + len);
            }
            at += len;
            after_match = len > 1;
            if at == n && len == 1 {
                break;
            }
            let synced = self.rsync.as_mut().is_some_and(Rsync::take);
            if symbols == full || gzip_end || synced {
                block = Some(Planned { tokens: k, plain: at, stored: block_start >= slides * w, pad: synced });
                block_start = at;
                symbols = 0;
                self.dist_freq = [0; 30];
                break;
            }
        }
        if block.is_none() {
            // The step at the end, which finds no input (after a literal it wrote that literal).
            if after_match {
                step(n, &mut slides, &mut read);
            }
            self.done = true;
            block = Some(Planned { tokens: tokens.len(), plain: n, stored: block_start >= slides * w, pad: false });
        }
        (self.slides, self.read, self.block_start, self.symbols) = (slides, read, block_start, symbols);
        (self.k, self.at, self.after_match) = (k, at, after_match);
        block
    }
}

/// Not part of the public API: for research tools and this crate's tests. The stream zlib's
/// lazy matching writes for `tokens` of `plain` (see `write`; `serial`: in one pass).
///
/// # Panics
/// If the settings are out of range; may panic if the tokens do not make `plain`.
#[doc(hidden)]
pub fn write_tokens<'a, M>(plain: &[u8], s: Settings, tokens: &[Token], serial: bool, map: M) -> Vec<u8>
where
    M: Fn(usize, &(dyn Fn(usize) -> Piece<'a> + Sync)) -> Vec<Piece<'a>>,
{
    assert!(s.valid(), "settings out of range");
    write(plain, s, tokens, (serial, usize::MAX), &map)
}

/// Blocks per group of [`write`]'s work (groups are at most [`GROUPS`]).
const GROUPS: usize = 64;

/// The stream of `tokens` of `plain` in the blocks [`plan`] finds: their codings in groups by
/// `map`, then each group's bits from its offset (a stored block's padding depends on it), the
/// groups joined where they share a byte. `serial` (the caller has one thread): one group,
/// whose blocks are chosen and written in one pass (in groups each block's symbols are counted
/// and its trees built twice: a third of the time of writing a 32 MB tar's stream).
#[allow(clippy::disallowed_methods)] // one choice a planned block (`per` a group, its room made first; `choices` from the groups' own, whose sum `plan` bounds), 64 group starts at most, the output within the room of its size counted (`bit`), at most 3.5 bytes a plain byte (stored blocks)
pub(super) fn write<'a, M>(plain: &[u8], s: Settings, tokens: &[Token], (serial, max_out): (bool, usize), map: &M) -> Vec<u8>
where
    M: Fn(usize, &(dyn Fn(usize) -> Piece<'a> + Sync)) -> Vec<Piece<'a>>,
{
    if serial {
        return write_serial(plain, s, tokens, max_out);
    }
    let lit_bufsize = 1usize << (s.mem_level + 6);
    let fixed = s.strategy == Strategy::Fixed;
    let blocks = plan(plain, s, tokens);
    let per = blocks.len().div_ceil(GROUPS).max(1);
    let groups = blocks.len().div_ceil(per);
    let range = |b: usize| {
        let (t0, p0) = if b == 0 { (0, 0) } else { (blocks[b - 1].tokens, blocks[b - 1].plain) };
        (t0..blocks[b].tokens, p0..blocks[b].plain)
    };
    let tally = |bl: &mut Blocks, t: Range<usize>| {
        for &tok in &tokens[t] {
            match tok {
                Token::Literal(b) => bl.literal(b),
                Token::Copy { len, dist } => bl.copy(usize::from(dist), usize::from(len)),
            };
        }
    };
    // Each group's first bit, from every block's coding chosen first (where there are groups
    // to write apart: one group is written as it is chosen).
    let choices: Vec<Choice> = if groups > 1 {
        map(groups, &|g| {
            let mut bl = Blocks::new(lit_bufsize, false, fixed);
            let mut out = Vec::with_capacity(per);
            for (b, planned) in blocks.iter().enumerate().take((g + 1) * per).skip(g * per) {
                let (t, p) = range(b);
                tally(&mut bl, t);
                out.push(bl.choose(planned.stored, p.len()));
                bl.init_block();
            }
            Piece(Work::Choices(out))
        })
        .into_iter()
        .flat_map(Piece::choices)
        .collect()
    } else {
        Vec::new()
    };
    let mut starts = Vec::with_capacity(groups);
    if groups == 1 {
        starts.push(0);
    }
    let mut bit = 0u64;
    for (b, &c) in choices.iter().enumerate() {
        if b % per == 0 {
            starts.push(bit);
        }
        bit += match c {
            Choice::Fixed(n) | Choice::Dynamic(n, _) => n,
            Choice::Stored => (bit + 3).next_multiple_of(8) - bit + 32 + 8 * range(b).1.len() as u64,
        };
        if blocks[b].pad && !bit.is_multiple_of(8) {
            bit = (bit + 3).next_multiple_of(8) + 32;
        }
    }
    let coded = map(groups, &|g| {
        let (from, to) = (g * per, ((g + 1) * per).min(blocks.len()));
        let start = if from == 0 { (0, 0) } else { (blocks[from - 1].tokens, blocks[from - 1].plain) };
        let mut own = blocks[from..to].iter().enumerate().map(|(k, &b)| (b, from + k == blocks.len() - 1));
        #[allow(clippy::cast_possible_truncation)]
        Piece(Work::Coded(emit_blocks((plain, s, tokens), &mut own, (start, (starts[g] % 8) as u32), (choices.get(from..).unwrap_or_default(), max_out))))
    });
    let mut out = Vec::with_capacity(usize::try_from(bit.div_ceil(8)).unwrap_or(0) + 8);
    for (g, piece) in coded.into_iter().enumerate() {
        let bytes = piece.coded();
        match (starts[g] % 8 != 0, bytes.split_first(), out.last_mut()) {
            (true, Some((&first, rest)), Some(shared)) => {
                *shared |= first;
                out.extend_from_slice(rest);
            }
            _ => out.extend_from_slice(&bytes),
        }
    }
    out
}

/// [`write`] on one thread: each block written as it is planned, no table of them kept (with
/// `--rsyncable` a delta can have one ended every few symbols).
fn write_serial(plain: &[u8], s: Settings, tokens: &[Token], max_out: usize) -> Vec<u8> {
    let mut planned = Plan::new(plain, s, tokens).peekable();
    let mut blocks = core::iter::from_fn(|| {
        let block = planned.next()?;
        Some((block, planned.peek().is_none()))
    });
    emit_blocks((plain, s, tokens), &mut blocks, ((0, 0), 0), (&[], max_out))
}

/// The bits of the blocks `blocks` gives (each with whether the stream ends with it), from the
/// bit `first` of a byte on, their tokens and plain text from `start` on, until they take more
/// than `max_out` bytes (the stream is longer than that whatever follows); `choices`: their
/// codings, where found first.
fn emit_blocks((plain, s, tokens): (&[u8], Settings, &[Token]), blocks: &mut dyn Iterator<Item = (Planned, bool)>, (start, first): ((usize, usize), u32), (choices, max_out): (&[Choice], usize)) -> Vec<u8> {
    let mut bl = Blocks::new(1usize << (s.mem_level + 6), false, s.strategy == Strategy::Fixed);
    bl.bits = BitWriter::starting_at(first);
    let (mut t0, mut p0) = start;
    for (k, (planned, last)) in blocks.enumerate() {
        for &tok in &tokens[t0..planned.tokens] {
            match tok {
                Token::Literal(b) => bl.literal(b),
                Token::Copy { len, dist } => bl.copy(usize::from(dist), usize::from(len)),
            };
        }
        let p = p0..planned.plain;
        (t0, p0) = (planned.tokens, planned.plain);
        let choice = bl.choose(planned.stored, p.len());
        debug_assert!(choices.get(k).is_none_or(|&c| c == choice), "the same choice twice");
        bl.emit(choice, planned.stored.then(|| &plain[p]), last);
        if planned.pad {
            bl.gzip_pad();
        }
        if bl.bits.out.len() > max_out {
            break;
        }
    }
    bl.bits.align();
    bl.bits.bytes()
}

#[cfg(test)]
// Streams compared whole: assert_eq! would print them.
#[allow(clippy::unwrap_used, clippy::cast_possible_truncation, clippy::manual_assert_eq)]
mod tests {
    use super::super::{Settings, Strategy, deflate};
    use super::*;

    fn sequential<'a>(n: usize, f: &(dyn Fn(usize) -> Piece<'a> + Sync)) -> Vec<Piece<'a>> {
        (0..n).map(f).collect()
    }

    /// Text-like data with repeats near and far, runs, and noise.
    fn sample(seed: u64, len: usize) -> Vec<u8> {
        let mut x = seed | 1;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let r = next();
            match r % 7 {
                0 | 1 if out.len() > 300 => {
                    let back = 1 + (next() as usize % out.len().min(40_000));
                    let n = 3 + (next() as usize % 300);
                    let from = out.len() - back;
                    for k in 0..n {
                        let b = out[from + k];
                        out.push(b);
                    }
                }
                2 => out.extend(core::iter::repeat_n((r >> 8) as u8, (r >> 16) as usize % 600)),
                3 => out.extend((0..(r >> 8) as usize % 50).map(|_| next() as u8)),
                _ => out.extend((0..(r >> 8) as usize % 40).map(|k| b"the quick brown fox "[k % 20])),
            }
        }
        out.truncate(len);
        out
    }

    /// A stream whose joined tokens cannot be held (a growth failing, as on a 32-bit target past
    /// 343 MiB of plain text) is `None` for a decoder, never a panic (C20 sweep N9: `expect`).
    #[test]
    fn joins_that_cannot_be_held_are_none() {
        let plain = sample(5, 300_000);
        let s = Settings { level: 6, ..Settings::default() };
        assert!(deflate_parallel_within(&plain, s, 1 << 16, sequential).is_some_and(|d| d == deflate(&plain, s)));
        crate::faults::fail(1);
        assert!(deflate_parallel_within(&plain, s, 1 << 16, sequential).is_none());
    }

    #[test]
    fn pieces_give_zlibs_bytes() {
        let mut checked = 0;
        for (seed, len) in [(1, 300_000), (2, 150_000), (3, 1_000_000), (4, 70_000)] {
            let plain = sample(seed, len);
            for level in [4u8, 6, 9] {
                for (mem_level, window_bits, strategy) in [(8, 15, Strategy::Default), (9, 15, Strategy::Filtered), (1, 9, Strategy::Default), (5, 12, Strategy::Fixed)] {
                    let s = Settings { level, mem_level, window_bits, strategy, tool: Tool::Zlib };
                    let want = deflate(&plain, s);
                    for piece in [1 << 12, 20_000, 1 << 16] {
                        let (got, joins) = joined(&plain, s, piece, sequential);
                        assert!(got == want, "seed {seed}, {s:?}, pieces of {piece}");
                        let p = piece.max(1 << window_bits);
                        let cuts = if len < 2 * p { 0 } else { len.div_ceil(p) - 1 };
                        assert!(joins == cuts, "seed {seed}, {s:?}, pieces of {piece}: {joins} of {cuts} cuts joined");
                        checked += 1;
                    }
                }
            }
        }
        assert_eq!(checked, 144);
    }

    #[test]
    fn pieces_of_a_recipe_one_by_one_or_mapped() {
        use super::super::{Chunks, Recipe, deflate_recipe, deflate_recipe_with};
        let plain = sample(5, 500_000);
        for size in [1 << 16, 100_000, 1 << 20] {
            for dictionary in [false, true] {
                let recipe = Recipe { settings: Settings::default(), chunks: Some(Chunks { size, dictionary }) };
                let mapped = deflate_recipe_with(&plain, recipe, |n, f| (0..n).rev().map(f).collect::<Vec<_>>().into_iter().rev().collect());
                assert!(mapped == deflate_recipe(&plain, recipe), "pieces of {size}, dictionary {dictionary}");
            }
        }
    }

    #[test]
    fn incompressible_and_uniform_input() {
        let mut x = 7u64;
        let noise: Vec<u8> = (0..400_000)
            .map(|_| {
                x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                (x >> 56) as u8
            })
            .collect();
        let zeros = vec![0u8; 400_000];
        for plain in [noise, zeros] {
            for level in [5u8, 9] {
                let s = Settings { level, ..Settings::default() };
                assert!(deflate_parallel(&plain, s, 1 << 15, sequential) == deflate(&plain, s));
            }
        }
    }
}

#[cfg(test)]
mod join_tests {
    use super::*;

    /// [`join`] grows the tokens as the extend it stands for does (the same capacities while
    /// doubling succeeds: on 64-bit targets always).
    #[test]
    fn joins_grow_as_extends() {
        let one = |n: usize| vec![Token::Literal(1); n];
        for (first, more) in [(0, 0), (0, 5), (4, 1), (4, 5), (100, 3), (100, 300), (1000, 24)] {
            let (mut a, mut b) = (one(first), one(first));
            assert_eq!(join(&mut a, &one(more)), Some(()));
            b.extend_from_slice(&one(more));
            assert_eq!((a.len(), a.capacity()), (b.len(), b.capacity()), "{first} {more}");
        }
    }

    /// On 32-bit targets a stream's tokens of 180 million at a capacity set exactly (by a piece's
    /// extend) grow by half: doubling asked for 2.16 GB, more than a `Vec` holds ("capacity
    /// overflow"), within the 2^28 tokens of the container's 256 MiB (council round 13 sweep).
    /// About 1.1 GB written and 1.6 GB of address space.
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "about 1.1 GB written and 1.6 GB of address space on i686: run explicitly"]
    fn joins_past_1_gib_grow_by_half() {
        let n = 180_000_000;
        let mut tokens = Vec::with_capacity(n);
        tokens.resize(n, Token::Literal(0));
        assert_eq!(tokens.capacity(), n);
        assert!((2 * n).checked_mul(size_of::<Token>()).is_none_or(|b| b > isize::MAX.unsigned_abs()), "doubling passes what a Vec holds");
        assert_eq!(join(&mut tokens, &[Token::Literal(7)]), Some(()));
        assert_eq!(tokens.len(), n + 1);
        assert_eq!(tokens[n], Token::Literal(7));
        assert!(tokens.capacity() > n + n / 4, "{}", tokens.capacity());
    }
}
