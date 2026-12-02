//! The public writers of corrections take a caller's `Stream` (every field public). Its coded
//! blocks must take the tokens in order, each once, and its blocks must make exactly its plain
//! text (stored blocks' lengths counted wide): a stream whose blocks overlap, skip or reorder
//! tokens, or whose stored blocks sum past the text (past 4 GiB on 32-bit targets), is refused
//! (`None`), rather than indexed past or summed over (council round 3: Sol M2, Neon M1). A random
//! mutation of real streams' block ranges and lengths never panics.

#![cfg(feature = "correct")]
#![allow(clippy::unwrap_used)]

use ndelta_deflate::correct::{corrections_if, corrections_if_up_to, corrections_inflated, corrections_reusing};
use ndelta_deflate::inflate::{Block, Coding, Stream, Token, inflate_tokens};
use ndelta_deflate::zlib::{Settings, deflate};
use std::borrow::Cow;

fn text(len: usize, seed: u32) -> Vec<u8> {
    (0..).flat_map(|k: u32| format!("line {k}: {}\n", k.wrapping_mul(7919).wrapping_add(seed) % 101).into_bytes()).take(len).collect()
}

/// Every public writer of corrections on `stream` (raw deflate data `raw`).
fn all(stream: &Stream, raw: &[u8]) -> [Option<Vec<u8>>; 4] {
    [
        corrections_inflated(stream, raw),
        corrections_reusing(stream, raw, None),
        corrections_if(stream, raw, None, &|_| true),
        corrections_if_up_to(stream, raw, None, &|_| true, 1 << 20),
    ]
}

const NONE: [Option<Vec<u8>>; 4] = [None, None, None, None];

fn fixed(tokens: core::ops::Range<usize>, plain: core::ops::Range<usize>, last: bool) -> Block {
    Block { last, coding: Coding::Fixed, tokens, plain }
}

#[test]
fn blocks_that_take_tokens_twice_are_refused() {
    let raw = deflate(b"aaaa", Settings::default());
    // Two fixed blocks naming the same token (the text two bytes), and the same two tokens
    // (four bytes).
    let one = Stream { plain: Cow::Borrowed(b"aa"), blocks: vec![fixed(0..1, 0..1, false), fixed(0..1, 1..2, true)], tokens: vec![Token::Literal(b'a')], ..Stream::default() };
    assert_eq!(all(&one, &raw), NONE);
    let two = Stream {
        plain: Cow::Borrowed(b"aaaa"),
        blocks: vec![fixed(0..2, 0..2, false), fixed(0..2, 2..4, true)],
        tokens: vec![Token::Literal(b'a'), Token::Literal(b'a')],
        ..Stream::default()
    };
    assert_eq!(all(&two, &raw), NONE);
}

#[test]
fn blocks_that_skip_or_reorder_tokens_are_refused() {
    // Dynamic blocks of a longer text: several blocks with tokens.
    let plain = text(400_000, 0);
    let raw = deflate(&plain, Settings::default());
    let stream = inflate_tokens(&raw, usize::MAX).unwrap();
    assert!(all(&stream, &raw).iter().all(Option::is_some), "the stream as inflated");
    let coded: Vec<usize> = (0..stream.blocks.len()).filter(|&k| !stream.blocks[k].tokens.is_empty()).collect();
    assert!(coded.len() >= 2, "blocks: {}", stream.blocks.len());
    let (a, b) = (coded[0], coded[1]);
    let mut swapped = stream.clone();
    let (ra, rb) = (swapped.blocks[a].tokens.clone(), swapped.blocks[b].tokens.clone());
    (swapped.blocks[a].tokens, swapped.blocks[b].tokens) = (rb, ra);
    let mut skipped = stream.clone();
    skipped.blocks[a].tokens.end -= 1;
    let mut short = stream.clone();
    let last = *coded.last().unwrap();
    short.blocks[last].tokens.end -= 1;
    let mut extra = stream.clone();
    extra.tokens.push(Token::Literal(b'x'));
    let mut longer = stream.clone();
    longer.plain.to_mut().push(b'x');
    for (what, bad) in [("swapped", swapped), ("a token skipped", skipped), ("the last token left out", short), ("a token past the blocks", extra), ("text past the blocks", longer)] {
        assert_eq!(all(&bad, &raw), NONE, "{what}");
    }
}

#[test]
fn stored_blocks_past_the_text_are_refused() {
    let raw = deflate(b"", Settings::default());
    // 65,540 stored blocks of 65,535 bytes: past 4 GiB, which a 32-bit position does not hold.
    let block = Block { last: false, coding: Coding::Stored { padding: 0, len: u16::MAX }, tokens: 0..0, plain: 0..0 };
    let stream = Stream { blocks: vec![block; 65_540], ..Stream::default() };
    assert_eq!(all(&stream, &raw), NONE);
    // A stored block longer than the text.
    let plain = text(1000, 1);
    let raw = deflate(&plain, Settings { level: 0, ..Settings::default() });
    let mut stream = inflate_tokens(&raw, usize::MAX).unwrap();
    let Some(Coding::Stored { len, .. }) = stream.blocks.iter_mut().map(|b| &mut b.coding).find(|c| matches!(c, Coding::Stored { .. })) else {
        panic!("a stored block");
    };
    *len += 1;
    assert_eq!(all(&stream, &raw), NONE);
}

#[test]
fn random_ranges_and_lengths_never_panic() {
    let mut x = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = |n: usize| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        usize::try_from(x % n.max(1) as u64).unwrap()
    };
    let mut refused = 0;
    for (len, level) in [(300, 6), (12_000, 1), (40_000, 6), (9_000, 0)] {
        let plain = text(len, 2);
        let raw = deflate(&plain, Settings { level, ..Settings::default() });
        let stream = inflate_tokens(&raw, usize::MAX).unwrap();
        for _ in 0..100 {
            let mut bad = stream.clone();
            let n = bad.tokens.len() + 3;
            for _ in 0..=next(3) {
                let k = next(bad.blocks.len());
                let block = &mut bad.blocks[k];
                match next(6) {
                    0 => block.tokens.start = next(n),
                    1 => block.tokens.end = next(n),
                    2 => block.tokens = next(n)..next(n),
                    3 => {
                        if let Coding::Stored { len, .. } = &mut block.coding {
                            *len = u16::try_from(next(65_536)).unwrap();
                        } else {
                            block.coding = Coding::Stored { padding: 0, len: u16::try_from(next(65_536)).unwrap() };
                        }
                    }
                    4 => block.coding = Coding::Fixed,
                    _ => {
                        let other = next(bad.blocks.len());
                        bad.blocks.swap(k, other);
                    }
                }
            }
            refused += usize::from(corrections_inflated(&bad, &raw).is_none());
        }
    }
    assert!(refused > 0);
}
