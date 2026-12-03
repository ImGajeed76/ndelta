//! The `zlib` functions that take a caller's inflated `Stream` (every field public): finding a
//! recipe ([`find_recipe`] and its variants) and following a base with a check
//! ([`follow_tokens`] with `Some(stream)`, [`find_following`]). A stream no inflate makes is
//! refused (`None`) rather than indexed past (council round 4: Opus M1, Sol M2): by a recipe's
//! search, blocks whose token or text ranges are not where an inflate puts them; by a check, blocks
//! that do not take its tokens in order (what its walk indexes; its other results are compared
//! with the stream's bytes). Streams inflate makes give what they gave before; a random mutation of
//! real streams' blocks never panics.

#![allow(clippy::unwrap_used)]

use ndelta_deflate::inflate::{Block, Coding, Stream, Token, inflate_packed, inflate_tokens};
use ndelta_deflate::zlib::{Following, Settings, Strategy, Tool, deflate, find_following, find_recipe, find_recipe_counted, follow_tokens};
use std::borrow::Cow;

fn text(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..)
        .flat_map(|k: u32| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            format!("row {k}: value {} of {}\n", x % 1000, (x >> 20) % 37).into_bytes()
        })
        .take(len)
        .collect()
}

fn on_one_thread<'a>(n: usize, f: &(dyn Fn(usize) -> ndelta_deflate::zlib::Piece<'a> + Sync)) -> Vec<ndelta_deflate::zlib::Piece<'a>> {
    (0..n).map(f).collect()
}

fn lazy() -> Settings {
    Settings { level: 6, mem_level: 8, window_bits: 15, strategy: Strategy::Default, tool: Tool::Zlib }
}

/// A base text, a text edited from it in a few places, its deflate, and that inflated.
fn edited(len: usize) -> (Vec<u8>, Vec<u8>, Vec<u8>, Stream<'static>) {
    let base = text(len, 5);
    let mut new = base.clone();
    for k in 0..8 {
        let at = (k + 1) * (len / 9);
        new[at] ^= 0x20;
    }
    let raw = deflate(&new, lazy());
    let inflated = inflate_tokens(&raw, usize::MAX).unwrap();
    (base, new, raw, inflated)
}

/// Opus's case: an empty stored block not at the end whose text starts past the text (the
/// recipe's marker), and no setting that rebuilds the bytes.
#[test]
fn a_marker_past_the_text_is_refused() {
    let stored = Block { last: false, coding: Coding::Stored { padding: 0, len: 0 }, tokens: 0..0, plain: 65_536..65_536 };
    let fixed = |last| Block { last, coding: Coding::Fixed, tokens: 0..0, plain: 0..0 };
    let stream = Stream { plain: Cow::Owned(vec![0; 10]), blocks: vec![fixed(false), stored, fixed(true)], ..Stream::default() };
    assert_eq!(find_recipe(&stream, b"not a stream that rebuilds"), None);
    assert_eq!(find_recipe_counted(&stream, b"x", usize::MAX, on_one_thread), None);
}

/// A stream deflated in pieces of 64 KiB (an empty stored block after each) whose first piece's
/// end names tokens past the stream's.
#[test]
fn a_first_piece_past_the_tokens_is_refused() {
    let plain = text(200_000, 3);
    let raw = deflate(&plain, lazy());
    let mut stream = inflate_tokens(&raw, usize::MAX).unwrap();
    let n = stream.tokens.len();
    // An empty stored block at 64 KiB naming tokens past the end.
    let cut = stream.blocks.iter().position(|b| b.plain.end > 65_536).unwrap();
    let at = stream.blocks[cut].plain.start;
    let marker = Block { last: false, coding: Coding::Stored { padding: 0, len: 0 }, tokens: n + 5..n + 9, plain: 65_536..65_536 };
    stream.blocks.insert(cut + 1, marker);
    assert!(at <= 65_536);
    assert_eq!(find_recipe(&stream, b"other bytes"), None);
}

/// A check whose blocks run past its tokens, on a text of several pieces: the piece after the
/// first starts its check inside a block it then walks past the tokens.
#[test]
fn a_check_past_its_tokens_is_refused() {
    let (base, new, raw, inflated) = edited(2_600_000);
    let following = Following::new(&base, inflate_packed(&deflate(&base, lazy()), usize::MAX).unwrap()).unwrap();
    let whole = follow_tokens(&new, lazy(), &following, Some(&inflated), &[], on_one_thread).unwrap();
    assert!(find_following(&inflated, &raw, &following, 1 << 20, on_one_thread).is_some());
    // The tokens cut short where the second piece starts; the blocks as they were.
    let mut short = inflated.clone();
    let mut pos = 0;
    let keep = short
        .tokens
        .iter()
        .position(|t| {
            pos += match *t {
                Token::Literal(_) => 1,
                Token::Copy { len, .. } => usize::from(len),
            };
            pos > new.len() / 2
        })
        .unwrap();
    short.tokens.truncate(keep);
    assert_eq!(follow_tokens(&new, lazy(), &following, Some(&short), &[], on_one_thread).map(|f| f.tokens), None);
    assert_eq!(find_following(&short, &raw, &following, 1 << 20, on_one_thread).map(|(s, _)| s), None);
    // A block whose text runs past the text: not indexed by the walk (no panic), and what is found
    // is compared with the stream's bytes.
    let mut long = inflated.clone();
    let last = long.blocks.len() - 1;
    long.blocks[last].plain.end += 1_000_000;
    let _ = follow_tokens(&new, lazy(), &following, Some(&long), &[], on_one_thread);
    if let Some((s, _)) = find_following(&long, &raw, &following, 1 << 20, on_one_thread) {
        assert_eq!(s, lazy());
    }
    // The stream as inflated: as before.
    assert_eq!(follow_tokens(&new, lazy(), &following, Some(&inflated), &[], on_one_thread).unwrap().tokens, whole.tokens);
}

#[test]
fn random_blocks_never_panic() {
    let mut x = 0x2545_f491_4f6c_dd1d_u64;
    let mut next = |n: usize| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        usize::try_from(x % n.max(1) as u64).unwrap()
    };
    let (base, new, raw, inflated) = edited(700_000);
    let following = Following::new(&base, inflate_packed(&deflate(&base, lazy()), usize::MAX).unwrap()).unwrap();
    // A stream in pieces of 64 KiB too (the recipe's markers).
    let chunked: Vec<u8> = {
        let plain = text(300_000, 9);
        let d = ndelta_deflate::zlib::Recipe { settings: lazy(), chunks: Some(ndelta_deflate::zlib::Chunks { size: 65_536, dictionary: false }) };
        ndelta_deflate::zlib::deflate_recipe(&plain, d)
    };
    let pieces = inflate_tokens(&chunked, usize::MAX).unwrap();
    assert!(find_recipe(&pieces, &chunked).is_some_and(|r| r.chunks.is_some()));
    let mut refused = 0;
    for round in 0..120 {
        let (stream, bytes) = if round % 2 == 0 { (&inflated, &raw) } else { (&pieces, &chunked) };
        let mut bad = stream.clone();
        let (n, len) = (bad.tokens.len() + 3, bad.plain.len() + 70_000);
        for _ in 0..=next(3) {
            let k = next(bad.blocks.len());
            let block = &mut bad.blocks[k];
            match next(8) {
                0 => block.tokens.start = next(n),
                1 => block.tokens.end = next(n),
                2 => block.plain.start = next(len),
                3 => block.plain.end = next(len),
                4 => block.coding = Coding::Stored { padding: 0, len: 0 },
                5 => block.coding = Coding::Fixed,
                6 => bad.tokens.truncate(next(n)),
                _ => {
                    let other = next(bad.blocks.len());
                    bad.blocks.swap(k, other);
                }
            }
        }
        let recipe = find_recipe(&bad, bytes);
        if round % 2 == 0 {
            let followed = follow_tokens(&new, lazy(), &following, Some(&bad), &[], on_one_thread);
            refused += usize::from(followed.is_none());
        }
        refused += usize::from(recipe.is_none());
    }
    assert!(refused > 0);
}

/// Markers near the end of `usize` (council round 5, all three): a caller's empty stored blocks at
/// `usize::MAX` (and just past half of it) are refused, not multiplied past `usize` in the marker
/// test before the blocks are checked (a panic where overflow is checked: debug, test, gate).
#[test]
fn markers_near_the_end_of_usize_are_refused() {
    let stored = |at| Block { last: false, coding: Coding::Stored { padding: 0, len: 0 }, tokens: 0..0, plain: at..at };
    let fixed = |last| Block { last, coding: Coding::Fixed, tokens: 0..0, plain: 0..0 };
    for (first, second) in [(usize::MAX, usize::MAX), (usize::MAX / 2 + 1, usize::MAX), (usize::MAX / 2 + 1, 0)] {
        let blocks = vec![fixed(false), stored(first), stored(second), fixed(true)];
        let stream = Stream { plain: Cow::Owned(vec![0; 10]), blocks, ..Stream::default() };
        assert_eq!(find_recipe(&stream, b"not a stream that rebuilds"), None);
        assert_eq!(find_recipe_counted(&stream, b"x", usize::MAX, on_one_thread), None);
    }
}
