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
//! tokens. The blocks depend on the tokens alone and are written afterwards, in one pass.

use alloc::vec;
use alloc::vec::Vec;

use super::{Deflater, MIN_LOOKAHEAD, Settings, Strategy};
use crate::inflate::Token;
use crate::trees::Blocks;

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
    fn new(start: usize, record: bool) -> Self {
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

/// A piece of [`deflate_parallel`]: its deflate, stopped at the next piece's start.
#[allow(missing_debug_implementations)]
pub struct Piece<'a> {
    d: Deflater<'a>,
    ended: bool,
}

/// Whether `settings` deflate with lazy matching (what [`deflate_parallel`] splits).
fn lazy(settings: Settings) -> bool {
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
/// If the settings are out of range.
pub fn deflate_parallel<'a, M>(plain: &'a [u8], settings: Settings, piece: usize, map: M) -> Vec<u8>
where
    M: FnOnce(usize, &(dyn Fn(usize) -> Piece<'a> + Sync)) -> Vec<Piece<'a>>,
{
    joined(plain, settings, piece, map).0
}

/// [`deflate_parallel`], and how many pieces the parse joined (the others it ran through).
fn joined<'a, M>(plain: &'a [u8], settings: Settings, piece: usize, map: M) -> (Vec<u8>, usize)
where
    M: FnOnce(usize, &(dyn Fn(usize) -> Piece<'a> + Sync)) -> Vec<Piece<'a>>,
{
    assert!(settings.valid(), "settings out of range");
    let w = 1usize << settings.window_bits;
    if !splits(settings, plain.len(), piece) {
        return (super::deflate(plain, settings), 0);
    }
    let piece = piece.max(w);
    let n = plain.len().div_ceil(piece);
    let start = |k: usize| {
        let at = k * piece;
        let mut d = Deflater::new(&plain[at..], settings, None);
        if k > 0 {
            d.set_dictionary(&plain[at - w..at]);
            d.origin = at - w;
        }
        d.rec = Some(Rec::new(at, k > 0));
        d.stop = if k + 1 < n { at + piece } else { usize::MAX };
        let ended = d.slow_until();
        Piece { d, ended }
    };
    let pieces = map(n, &start);
    assert_eq!(pieces.len(), n, "one piece for each start");
    let mut pieces = pieces.into_iter();
    let Some(Piece { d: mut runner, mut ended }) = pieces.next() else {
        unreachable!("at least two pieces")
    };
    let mut tokens = take(&mut runner);
    let mut joins = 0;
    for next in pieces {
        let start = next.d.rec.as_ref().map_or(0, |r| r.start);
        // The parse so far, one step at a time from the cut, until its state is the piece's.
        let mut joined = None;
        while !ended {
            let at = runner.origin + runner.strstart;
            if at >= start + RECORD.min(piece) {
                break;
            }
            if let Some(made) = next.d.rec.as_ref().and_then(|r| r.joins(at, runner.lazy_state())) {
                joined = Some(made);
                break;
            }
            runner.stop = at + 1;
            ended = runner.slow_until();
            tokens.append(&mut take(&mut runner));
        }
        match joined {
            Some(made) => {
                joins += 1;
                let Piece { mut d, ended: e } = next;
                let theirs = take(&mut d);
                tokens.extend_from_slice(&theirs[made..]);
                (runner, ended) = (d, e);
            }
            None => {
                // No join within the records: the parse runs through the piece itself.
                if !ended {
                    runner.stop = next.d.stop;
                    ended = runner.slow_until();
                    tokens.append(&mut take(&mut runner));
                }
            }
        }
    }
    if !ended {
        runner.stop = usize::MAX;
        runner.slow_until();
        tokens.append(&mut take(&mut runner));
    }
    if runner.match_available {
        tokens.push(Token::Literal(runner.window[runner.strstart - 1]));
    }
    (write(plain, settings, &tokens), joins)
}

/// The tokens a piece made so far, taken out of it.
fn take(d: &mut Deflater<'_>) -> Vec<Token> {
    d.rec.as_mut().map_or_else(Vec::new, |r| core::mem::take(&mut r.tokens))
}

/// The blocks zlib writes for lazy matching's `tokens` of `plain`. A block ends where the
/// symbol buffer fills; it may be stored only while its start is still in the window, which
/// depends on when the window slid: at the first step whose lookahead is short once the
/// position is `w + max_dist` into the window. Steps start at every position but inside
/// matches, and each token is written by the step after its first position.
fn write(plain: &[u8], s: Settings, tokens: &[Token]) -> Vec<u8> {
    let w = 1usize << s.window_bits;
    let max_dist = w - MIN_LOOKAHEAD;
    let n = plain.len();
    let mut blocks = Blocks::new(1usize << (s.mem_level + 6), false, s.strategy == Strategy::Fixed);
    // Slides so far, the end of the input read into the window, the block's start.
    let (mut slides, mut read, mut block_start) = (0usize, 0usize, 0usize);
    let step = |at: usize, slides: &mut usize, read: &mut usize| {
        if *read - at < MIN_LOOKAHEAD {
            if at - *slides * w >= w + max_dist {
                *slides += 1;
            }
            *read = n.min(*slides * w + 2 * w);
        }
    };
    let flush = |blocks: &mut Blocks, end: usize, slides: usize, block_start: &mut usize, last: bool| {
        let stored = (*block_start >= slides * w).then(|| &plain[*block_start..end]);
        blocks.flush(stored, end - *block_start, last);
        *block_start = end;
    };
    let mut at = 0;
    let mut after_match = true;
    for &t in tokens {
        if after_match {
            step(at, &mut slides, &mut read);
        }
        step(at + 1, &mut slides, &mut read);
        let (full, len) = match t {
            Token::Literal(b) => (blocks.literal(b), 1),
            Token::Copy { len, dist } => (blocks.copy(usize::from(dist), usize::from(len)), usize::from(len)),
        };
        at += len;
        after_match = len > 1;
        if full {
            flush(&mut blocks, at, slides, &mut block_start, false);
        }
    }
    // The step at the end, which finds no input (after a literal it wrote that literal).
    if after_match {
        step(n, &mut slides, &mut read);
    }
    flush(&mut blocks, n, slides, &mut block_start, true);
    blocks.bits.out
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

    #[test]
    fn pieces_give_zlibs_bytes() {
        let mut checked = 0;
        for (seed, len) in [(1, 300_000), (2, 150_000), (3, 1_000_000), (4, 70_000)] {
            let plain = sample(seed, len);
            for level in [4u8, 6, 9] {
                for (mem_level, window_bits, strategy) in [(8, 15, Strategy::Default), (9, 15, Strategy::Filtered), (1, 9, Strategy::Default), (5, 12, Strategy::Fixed)] {
                    let s = Settings { level, mem_level, window_bits, strategy };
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
