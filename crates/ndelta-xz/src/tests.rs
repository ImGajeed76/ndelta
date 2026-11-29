//! Differential tests against liblzma.

use std::prelude::rust_2024::*;
use std::{format, vec};

use liblzma::stream::{Action, Check, MtStreamBuilder, Status, Stream};

/// The xz stream liblzma makes of `plain` with `preset` (`0x80` set: extreme), `check` and
/// `block_size` (0: the single-threaded encoder).
pub(crate) fn liblzma_encode(plain: &[u8], preset: u8, check: u8, block_size: u64) -> Vec<u8> {
    let check = match check {
        0 => Check::None,
        1 => Check::Crc32,
        4 => Check::Crc64,
        _ => Check::Sha256,
    };
    let preset = u32::from(preset & 0x7f) | u32::from(preset >> 7) << 31;
    let mut lzma = if block_size == 0 {
        Stream::new_easy_encoder(preset, check).expect("encoder")
    } else {
        MtStreamBuilder::new()
            .preset(preset)
            .check(check)
            .block_size(block_size)
            .threads(2)
            .encoder()
            .expect("encoder")
    };
    let mut out = Vec::with_capacity(plain.len() + (1 << 16));
    loop {
        if out.len() == out.capacity() {
            out.reserve(1 << 16);
        }
        let read = usize::try_from(lzma.total_in()).unwrap_or(0);
        if lzma.process_vec(&plain[read..], &mut out, Action::Finish).expect("encode") == Status::StreamEnd {
            return out;
        }
    }
}

/// Test texts: text-like, binary-like, random, runs, and the empty text.
pub(crate) fn samples() -> Vec<Vec<u8>> {
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let words = ["delta ", "compression ", "of ", "text ", "and ", "binaries\n", "{\"key\": ", "1234, ", "the "];
    let mut text = Vec::new();
    while text.len() < 300_000 {
        text.extend_from_slice(words[(next() % words.len() as u64) as usize].as_bytes());
    }
    #[allow(clippy::cast_possible_truncation)]
    let binary: Vec<u8> = (0..200_000u32)
        .map(|i| if next() % 4 == 0 { next() as u8 } else { (i.wrapping_mul(2_654_435_761) >> 24) as u8 & 0x3f })
        .collect();
    #[allow(clippy::cast_possible_truncation)]
    let random: Vec<u8> = (0..70_000).map(|_| next() as u8).collect();
    let runs: Vec<u8> = (0..100_000u32).map(|i| if i % 5000 < 4000 { b'a' } else { b'b' }).collect();
    vec![Vec::new(), b"a".to_vec(), text, binary, random, runs]
}

#[test]
#[cfg_attr(miri, ignore = "calls liblzma (C) through FFI, which Miri cannot run")]
fn decodes_liblzma_streams() {
    for plain in samples() {
        for (preset, check, block) in [
            (0, 4, 0),
            (1, 1, 0),
            (3, 0, 0),
            (6, 4, 0),
            (9, 10, 0),
            (0x86, 4, 0),
            (0x80, 1, 0),
            (6, 4, 65_536),
            (2, 4, 100_000),
        ] {
            let stream = liblzma_encode(&plain, preset, check, block);
            let mut padded = stream.clone();
            padded.extend_from_slice(b"after");
            let decoded = crate::decode(&padded, usize::MAX);
            assert!(decoded == Some((stream.len(), plain.clone())), "preset {preset:#x} check {check} block {block} plain {} got {:?}", plain.len(), decoded.as_ref().map(|d| (d.0, d.1.len())));
            // Too little room, or a damaged stream, is refused.
            if !plain.is_empty() {
                assert_eq!(crate::decode(&stream, plain.len() - 1), None);
            }
            for cut in [stream.len() - 1, stream.len() / 2, 13] {
                assert_eq!(crate::decode(&stream[..cut], usize::MAX), None);
            }
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "calls liblzma (C) through FFI, which Miri cannot run")]
fn encodes_as_liblzma() {
    let mut failed = Vec::new();
    for (n, plain) in samples().into_iter().enumerate() {
        for (level, extreme, check, block) in [
            (0, false, 4, 0),
            (1, false, 1, 0),
            (2, false, 0, 0),
            (3, false, 4, 0),
            (4, false, 4, 0),
            (6, false, 4, 0),
            (9, false, 10, 0),
            (6, true, 4, 0),
            (3, true, 1, 0),
            (0, true, 4, 0),
            (6, false, 4, 65_536),
            (2, false, 4, 100_000),
            (6, false, 4, 1 << 20),
        ] {
            let preset = level | if extreme { 0x80 } else { 0 };
            let expected = liblzma_encode(&plain, preset, check, block);
            let params = crate::Params { level, extreme, check, block_size: block };
            let ours = crate::encode(&plain, params);
            assert_eq!(crate::encode_threads(&plain, params, (3, usize::MAX), usize::MAX), ours, "threads");
            if ours.as_ref() != Some(&expected) {
                let at = ours.as_ref().map(|o| o.iter().zip(&expected).position(|(a, b)| a != b));
                failed.push(format!("sample {n} ({} bytes) level {level} extreme {extreme} check {check} block {block}: ours {:?} bytes, liblzma {}, first difference {at:?}", plain.len(), ours.as_ref().map(Vec::len), expected.len()));
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// liblzma's stream with custom LZMA2 options (single-threaded).
fn liblzma_custom(plain: &[u8], level: u32, fast: bool, bt4: bool, nice: u32, depth: u32) -> Vec<u8> {
    use liblzma::stream::{Filters, LzmaOptions, MatchFinder, Mode};
    let mut o = LzmaOptions::new_preset(level).expect("preset");
    o.mode(if fast { Mode::Fast } else { Mode::Normal });
    o.match_finder(if bt4 { MatchFinder::BinaryTree4 } else { MatchFinder::HashChain4 });
    o.nice_len(nice);
    o.depth(depth);
    let mut filters = Filters::new();
    filters.lzma2(&o);
    let mut lzma = Stream::new_stream_encoder(&filters, Check::Crc64).expect("encoder");
    let mut out = Vec::with_capacity(plain.len() + (1 << 16));
    loop {
        if out.len() == out.capacity() {
            out.reserve(1 << 16);
        }
        let read = usize::try_from(lzma.total_in()).unwrap_or(0);
        if lzma.process_vec(&plain[read..], &mut out, Action::Finish).expect("encode") == Status::StreamEnd {
            return out;
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "calls liblzma (C) through FFI, which Miri cannot run")]
fn custom_options_as_liblzma() {
    // Parser and match finder in other combinations than the presets have, and odd nice
    // lengths and depths.
    for plain in samples().into_iter().skip(2) {
        for (fast, bt4, nice, depth) in [(true, true, 64, 0), (false, false, 64, 0), (false, true, 5, 1), (false, false, 273, 4)] {
            let expected = liblzma_custom(&plain, 6, fast, bt4, nice, depth);
            let mut o = crate::encode::Options::preset(6, false);
            o.fast = fast;
            o.mf = if bt4 { crate::mf::Kind::Bt4 } else { crate::mf::Kind::Hc4 };
            o.nice_len = nice;
            o.depth = depth;
            assert!(crate::encode_with(&plain, o, (4, 0), 1, usize::MAX) == Some(expected), "fast {fast} bt4 {bt4} nice {nice} depth {depth}");
        }
    }
}

/// On one thread a stream past the limit is given up (`None`), one block or LZMA2 chunk past
/// it at most; at a limit of its size it is the stream of [`crate::encode`].
#[test]
fn limited_streams_stop_past_the_limit() {
    let plain: Vec<u8> = (0..3u32 << 18).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
    for block_size in [0, 1 << 16] {
        let params = crate::Params { level: 0, extreme: false, check: 1, block_size };
        let stream = crate::encode(&plain, params).expect("encodes");
        assert_eq!(crate::encode_threads(&plain, params, (1, usize::MAX), stream.len()).as_deref(), Some(&stream[..]));
        assert_eq!(crate::encode_threads(&plain, params, (1, usize::MAX), stream.len() - 1), None);
        assert_eq!(crate::encode_threads(&plain, params, (1, usize::MAX), 1 << 10), None);
    }
}
