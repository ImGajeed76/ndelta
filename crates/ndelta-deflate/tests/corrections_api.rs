//! The public writers of corrections take a caller's `Stream` (every field public): one whose
//! blocks name tokens it does not have, whose copies are out of deflate's range or whose dynamic
//! header's counts do not match its lengths is refused (`None`), rather than indexed past (council
//! round 2: Sol 6, Neon M3).

#![cfg(feature = "correct")]
#![allow(clippy::unwrap_used)]

use ndelta_deflate::correct::{corrections_if, corrections_if_up_to, corrections_inflated, corrections_reusing};
use ndelta_deflate::inflate::{Coding, Stream, Token, inflate_tokens};
use ndelta_deflate::zlib::{Settings, deflate};

fn text(len: usize) -> Vec<u8> {
    (0..).flat_map(|k: u32| format!("line {k}: {}\n", k.wrapping_mul(7919) % 101).into_bytes()).take(len).collect()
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

#[test]
fn token_ranges_past_the_tokens_are_refused() {
    // A fixed block (a short text) and dynamic blocks (a longer one).
    for len in [40, 200_000] {
        let plain = text(len);
        let raw = deflate(&plain, Settings::default());
        let stream = inflate_tokens(&raw, usize::MAX).unwrap();
        assert!(stream.blocks.iter().any(|b| !b.tokens.is_empty()), "{len}");
        let tokens = stream.tokens.len();
        for k in 0..stream.blocks.len() {
            if stream.blocks[k].tokens.is_empty() {
                continue;
            }
            let start = stream.blocks[k].tokens.start;
            #[allow(clippy::reversed_empty_ranges)]
            for range in [start..tokens + 1, tokens + 5..tokens + 9, start + 1..start] {
                let mut bad = stream.clone();
                bad.blocks[k].tokens = range.clone();
                assert_eq!(all(&bad, &raw), [None, None, None, None], "{len}: block {k}, tokens {range:?}");
            }
        }
    }
}

#[test]
fn copies_and_headers_out_of_range_are_refused() {
    for len in [40, 200_000] {
        let plain = text(len);
        let raw = deflate(&plain, Settings::default());
        let stream = inflate_tokens(&raw, usize::MAX).unwrap();
        let copy = stream.tokens.iter().position(|t| matches!(t, Token::Copy { .. })).unwrap();
        for bad_copy in [Token::Copy { len: 0, dist: 1 }, Token::Copy { len: 259, dist: 1 }, Token::Copy { len: 3, dist: 0 }] {
            let mut bad = stream.clone();
            bad.tokens[copy] = bad_copy;
            assert_eq!(all(&bad, &raw), [None, None, None, None], "{len}: {bad_copy:?}");
        }
        if let Some(k) = stream.blocks.iter().position(|b| matches!(b.coding, Coding::Dynamic(_))) {
            let header = |change: &dyn Fn(&mut ndelta_deflate::inflate::Header)| {
                let mut bad = stream.clone();
                if let Coding::Dynamic(h) = &mut bad.blocks[k].coding {
                    change(h);
                }
                bad
            };
            for bad in [header(&|h| h.lengths.truncate(3)), header(&|h| h.lit_codes = 300), header(&|h| h.dist_codes = 31), header(&|h| h.cl_codes = 20)] {
                assert_eq!(all(&bad, &raw), [None, None, None, None], "{len}");
            }
        }
    }
}
