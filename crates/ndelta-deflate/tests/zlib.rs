//! The deflate against zlib 1.3.1: `zlib-1.3.1.txt` holds the length and FNV-1a hash of
//! zlib's raw deflate output of generated inputs for 225 settings each (written by Python's
//! `zlib` module), and the deflate must give the same bytes; every stream also inflates back
//! with the same tokens it was made of.
#![allow(clippy::unwrap_used, clippy::many_single_char_names, clippy::doc_markdown, missing_docs)]

use ndelta_deflate::inflate::{inflate, inflate_tokens};
use ndelta_deflate::zlib::{Chunks, Recipe, Settings, Strategy, Tool, deflate, deflate_parallel, deflate_recipe, find, reproduces};

fn xorshift(seed: u64) -> impl FnMut() -> u64 {
    let mut x = seed;
    move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    }
}

/// The inputs of the vectors: words, binary data with repeats, runs of three bytes.
fn generated(kind: u64, n: usize) -> Vec<u8> {
    let mut r = xorshift(0x9E37_79B9_7F4A_7C15 + kind);
    let words: Vec<Vec<u8>> = (0..64)
        .map(|_| {
            let l = r() % 7 + 1;
            #[allow(clippy::cast_possible_truncation)]
            (0..l).map(|_| 97 + (r() % 12) as u8).collect()
        })
        .collect();
    let mut out: Vec<u8> = Vec::new();
    while out.len() < n {
        let v = r();
        #[allow(clippy::cast_possible_truncation)]
        match kind {
            0 => {
                out.extend_from_slice(&words[(v % 64) as usize]);
                out.push(b' ');
            }
            1 => {
                if v.is_multiple_of(4) && out.len() > 300 {
                    let d = 1 + ((v >> 8) % 300) as usize;
                    let l = 3 + (v >> 20) % 40;
                    for _ in 0..l {
                        out.push(out[out.len() - d]);
                    }
                } else {
                    out.push((v >> 32) as u8);
                }
            }
            _ => {
                let b = ((v >> 16) % 3) as u8;
                out.extend(std::iter::repeat_n(b, 1 + ((v >> 24) % 300) as usize));
            }
        }
    }
    out.truncate(n);
    out
}

fn fnv(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3))
}

#[test]
fn same_bytes_as_zlib() {
    let vectors = include_str!("zlib-1.3.1.txt");
    let mut input = Vec::new();
    let mut checked = 0;
    for line in vectors.lines() {
        let f: Vec<&str> = line.split(' ').collect();
        if f[0] == "input" {
            input = generated(f[1].parse().unwrap(), f[2].parse().unwrap());
            assert_eq!(format!("{:016x}", fnv(&input)), f[3], "generator");
            continue;
        }
        let n = |i: usize| f[i].parse::<u8>().unwrap();
        let s = Settings { level: n(0), mem_level: n(1), window_bits: n(2), strategy: Strategy::ALL[usize::from(n(3))], tool: Tool::Zlib };
        let out = deflate(&input, s);
        assert_eq!((out.len().to_string(), format!("{:016x}", fnv(&out))), (f[4].to_owned(), f[5].to_owned()), "{s:?}");
        assert!(reproduces(&input, s, &out));
        let back = inflate_tokens(&out, 1 << 20).unwrap();
        assert_eq!(back.plain, input);
        assert_eq!(back.consumed, out.len());
        checked += 1;
    }
    assert_eq!(checked, 900);
}

/// GNU gzip 1.13 (`gzip -1` … `-9 -n`, also `--rsyncable`, the raw deflate inside):
/// `gzip-1.13.txt`, as `zlib-1.3.1.txt` (level, whether `--rsyncable`, length, hash); the
/// binary input makes gzip end blocks early at levels 3–9.
#[test]
fn same_bytes_as_gnu_gzip() {
    let mut input = Vec::new();
    let mut checked = 0;
    for line in include_str!("gzip-1.13.txt").lines() {
        let f: Vec<&str> = line.split(' ').collect();
        if f[0] == "input" {
            input = generated(f[1].parse().unwrap(), f[2].parse().unwrap());
            assert_eq!(format!("{:016x}", fnv(&input)), f[3], "generator");
            continue;
        }
        let tool = if f[1] == "1" { Tool::GzipRsyncable } else { Tool::Gzip };
        let s = Settings { level: f[0].parse().unwrap(), mem_level: 9, window_bits: 15, strategy: Strategy::Default, tool };
        let out = deflate(&input, s);
        assert_eq!((out.len().to_string(), format!("{:016x}", fnv(&out))), (f[2].to_owned(), f[3].to_owned()), "{s:?}");
        // Another level may give the same bytes; it must, exactly.
        assert_eq!(deflate(&input, find(&input, &out).unwrap()), out);
        // In pieces, as large streams are rebuilt.
        let pieces = deflate_parallel(&input, s, 1 << 16, |n, f| (0..n).map(f).collect());
        assert!(pieces == out, "{s:?} in pieces");
        checked += 1;
    }
    assert_eq!(checked, 54);
}

/// Chromium's zlib as Node.js bundles it (`deps/zlib` of v20.12.0 and v16.20.2, built with
/// SSE 4.2; raw deflate at memory level 8): `chromium-node20.txt` and `chromium-node16.txt`, as
/// `zlib-1.3.1.txt`; also in pieces of two sizes, as large streams are rebuilt.
#[test]
fn same_bytes_as_chromium_zlib() {
    let mut checked = 0;
    for (tool, vectors) in [(Tool::Chromium, include_str!("chromium-node20.txt")), (Tool::ChromiumCrc, include_str!("chromium-node16.txt"))] {
        let mut input = Vec::new();
        for line in vectors.lines() {
            let f: Vec<&str> = line.split(' ').collect();
            if f[0] == "input" {
                input = generated(f[1].parse().unwrap(), f[2].parse().unwrap());
                assert_eq!(format!("{:016x}", fnv(&input)), f[3], "generator");
                continue;
            }
            let n = |i: usize| f[i].parse::<u8>().unwrap();
            let s = Settings { level: n(0), mem_level: n(1), window_bits: n(2), strategy: Strategy::ALL[usize::from(n(3))], tool };
            let out = deflate(&input, s);
            assert_eq!((out.len().to_string(), format!("{:016x}", fnv(&out))), (f[4].to_owned(), f[5].to_owned()), "{s:?}");
            assert_eq!(deflate(&input, find(&input, &out).unwrap()), out);
            for piece in [1 << 16, 20_000] {
                let pieces = deflate_parallel(&input, s, piece, |n, f| (0..n).map(f).collect());
                assert!(pieces == out, "{s:?} in pieces of {piece}");
            }
            checked += 1;
        }
    }
    assert_eq!(checked, 520);
}

/// The `--rsyncable` of earlier gzip builds (sync points over 8192 bytes; no such gzip here to
/// write vectors): in pieces as in one go, found again, and with sync points of its own.
#[test]
fn earlier_rsyncable_alike_in_pieces() {
    for kind in 0..3 {
        let input = generated(kind, 200_000);
        for level in [1, 3, 6, 9] {
            let s = Settings { level, mem_level: 9, window_bits: 15, strategy: Strategy::Default, tool: Tool::GzipRsyncable8K };
            let out = deflate(&input, s);
            let pieces = deflate_parallel(&input, s, 1 << 16, |n, f| (0..n).map(f).collect());
            assert!(pieces == out, "{s:?} in pieces");
            assert_eq!(deflate(&input, find(&input, &out).unwrap()), out);
            assert_eq!(inflate(&out, 1 << 20).unwrap().plain, input);
            let newer = deflate(&input, Settings { tool: Tool::GzipRsyncable, ..s });
            assert!(kind == 2 || newer != out, "{s:?} differs from 1.13's --rsyncable");
        }
    }
}

#[test]
fn finds_the_settings() {
    let input = generated(0, 20000);
    let s = Settings { level: 4, mem_level: 3, window_bits: 11, strategy: Strategy::Filtered, tool: Tool::Zlib };
    let out = deflate(&input, s);
    let found = find(&input, &out).unwrap();
    // Another setting may give the same bytes; it must, exactly.
    assert_eq!(deflate(&input, found), out);
    let mut other = out.clone();
    let last = other.len() - 1;
    other[last] ^= 0x40;
    assert!(!reproduces(&input, s, &other));
    assert!(!reproduces(&input, s, &out[..out.len() - 1]));
    let mut wrong_plain = input.clone();
    wrong_plain[input.len() / 2] ^= 1;
    assert_eq!(find(&wrong_plain, &out), None);
    assert_eq!(find(&input[..input.len() - 1], &out), None);
}

#[test]
fn incompressible_in_stored_blocks() {
    // Random bytes at memory level 1: blocks of 127 literals, each stored (found by fuzzing).
    let mut r = xorshift(3);
    #[allow(clippy::cast_possible_truncation)]
    let input: Vec<u8> = (0..1000).map(|_| r() as u8).collect();
    for strategy in [Strategy::HuffmanOnly, Strategy::Default] {
        let s = Settings { level: 9, mem_level: 1, window_bits: 11, strategy, tool: Tool::Zlib };
        let out = deflate(&input, s);
        assert_eq!(deflate(&input, find(&input, &out).unwrap()), out);
    }
}

#[test]
fn settings_bytes() {
    for s in ndelta_deflate::zlib::candidates() {
        assert_eq!(Settings::from_bytes(s.to_bytes()), Some(s));
    }
}

/// The settings ndelta's encoder writes (`Settings::canonical`) are those `candidates` lists at
/// levels 1-9, and level 0 only as zlib's defaults (the stored-only recipe `00 67`).
#[test]
fn canonical_settings_are_the_candidates() {
    let stored = Settings { level: 0, ..Settings::default() };
    let candidates: std::collections::HashSet<Settings> = ndelta_deflate::zlib::candidates().collect();
    for bytes in 0..=u16::MAX {
        if let Some(s) = Settings::from_bytes(bytes.to_le_bytes()) {
            let written = if s.level == 0 { s == stored } else { candidates.contains(&s) };
            assert_eq!(s.canonical(), written, "{s:?}");
        }
    }
    assert_eq!(stored.to_bytes(), [0x00, 0x67]);
}

#[test]
fn level_zero_and_empty() {
    for input in [Vec::new(), generated(1, 70000)] {
        let s = Settings { level: 0, ..Settings::default() };
        let out = deflate(&input, s);
        assert_eq!(inflate(&out, 1 << 20).unwrap().plain, input);
        let out = deflate(&input, Settings::default());
        assert_eq!(inflate(&out, 1 << 20).unwrap().plain, input);
    }
}

#[test]
fn pieces_with_dictionaries() {
    use ndelta_deflate::zlib::{Chunks, Recipe, deflate_recipe, find_recipe, reproduces_recipe};
    // As LibreOffice's threaded deflater: 128 KiB pieces, each with the 32 KiB before it as
    // dictionary, sync flushes between.
    let input = generated(0, 300_000);
    for dictionary in [true, false] {
        let recipe = Recipe { settings: Settings::default(), chunks: Some(Chunks { size: 1 << 17, dictionary }) };
        let out = deflate_recipe(&input, recipe);
        assert_eq!(inflate(&out, 1 << 20).unwrap().plain, input);
        assert!(reproduces_recipe(&input, recipe, &out));
        let found = find_recipe(&inflate_tokens(&out, 1 << 20).unwrap(), &out).unwrap();
        assert_eq!(deflate_recipe(&input, found), out);
        assert_eq!(Recipe::from_bytes(&recipe.to_bytes()), Some(recipe));
    }
}

/// GNU gzip's `--rsyncable` sync points in pieces with dictionaries: each piece goes on from the
/// dictionary as one gzip run would, so a block ends after a symbol exactly when the bytes up to
/// some position in it sum to a multiple of the window (summed over the input itself, not the
/// rolling sum the deflate keeps), as in one deflate of the whole input.
#[test]
fn rsyncable_pieces_with_dictionaries() {
    use ndelta_deflate::inflate::Coding;
    use ndelta_deflate::zlib::{Chunks, Recipe, deflate_recipe, reproduces_recipe};
    for (tool, win) in [(Tool::GzipRsyncable, 4096), (Tool::GzipRsyncable8K, 8192)] {
        for kind in 0..2 {
            let input = generated(kind, 300_000);
            let synced: Vec<bool> = (0..input.len())
                .map(|q| q >= win && input[q + 1 - win..=q].iter().map(|&b| u64::from(b)).sum::<u64>() % win as u64 == 0)
                .collect();
            for level in [1, 6, 9] {
                let settings = Settings { level, mem_level: 9, window_bits: 15, strategy: Strategy::Default, tool };
                let size = 100_000;
                let pieces = Recipe { settings, chunks: Some(Chunks { size, dictionary: true }) };
                for (recipe, chunks) in [(Recipe { settings, chunks: None }, false), (pieces, true)] {
                    let out = deflate_recipe(&input, recipe);
                    assert!(reproduces_recipe(&input, recipe, &out));
                    let stream = inflate_tokens(&out, 1 << 20).unwrap();
                    assert_eq!(stream.plain, input);
                    // Each block's symbols' plain ranges: a sync point only in the last one, and one
                    // there before each padding (an empty stored block).
                    let mut at = 0;
                    let mut last = None;
                    for b in &stream.blocks {
                        if matches!(b.coding, Coding::Stored { len: 0, .. }) && !b.last && !(chunks && b.plain.start % size == 0) {
                            let r: std::ops::Range<usize> = last.clone().unwrap();
                            assert!(synced[r.clone()].contains(&true), "{recipe:?}: padding at {} without a sync point", r.end);
                        }
                        let n = b.tokens.len();
                        for (k, t) in stream.tokens[b.tokens.clone()].iter().enumerate() {
                            let len = match *t {
                                ndelta_deflate::inflate::Token::Literal(_) => 1,
                                ndelta_deflate::inflate::Token::Copy { len, .. } => usize::from(len),
                            };
                            assert!(k + 1 == n || !synced[at..at + len].contains(&true), "{recipe:?}: sync point in {}..{} inside a block", at, at + len);
                            last = Some(at..at + len);
                            at += len;
                        }
                        at = at.max(b.plain.end);
                    }
                }
            }
        }
    }
}

/// A stream deflated following a base stream of the same settings (`zlib::follow_tokens`):
/// the encoder's exceptions, then the decoder's tokens and bytes as one deflate's, for edits
/// that keep the length and that do not, in each tool.
#[test]
fn following_a_base_gives_deflates_bytes() {
    use ndelta_deflate::inflate::inflate_packed;
    use ndelta_deflate::zlib::{Following, deflate_following, follow_tokens};
    let mut checked = 0;
    // The second text is cut into pieces (of 1 MiB).
    for (kind, len) in [(0, 400_000), (1, 2_600_000)] {
        let base = generated(kind, len);
        let mut new = base.clone();
        // Replace, insert and delete here and there.
        let mut r = xorshift(7 + kind);
        for k in 0..12 + len / 100_000 {
            let at = usize::try_from(r() % (new.len() as u64 - 100)).unwrap();
            match k % 3 {
                0 => new[at] ^= 0x20,
                1 => drop(new.splice(at..at, *b"inserted text ")),
                _ => drop(new.drain(at..at + 37)),
            }
        }
        for tool in [Tool::Zlib, Tool::Gzip, Tool::GzipRsyncable, Tool::Chromium, Tool::ChromiumCrc] {
            for level in [4u8, 6, 9] {
                let mem_level = if matches!(tool, Tool::Gzip | Tool::GzipRsyncable) { 9 } else { 8 };
                let s = Settings { level, mem_level, window_bits: 15, strategy: Strategy::Default, tool };
                let base_stream = deflate(&base, s);
                let want = deflate(&new, s);
                let inflated = inflate_tokens(&want, 1 << 23).unwrap();
                let following = Following::new(&base, inflate_packed(&base_stream, 1 << 23).unwrap()).unwrap();
                let enc = follow_tokens(&new, s, &following, Some(&inflated), &[], |n, f| (0..n).map(f).collect()).unwrap_or_else(|| panic!("{s:?}: own parse"));
                assert!(enc.deflated < new.len() * 3 / 4, "{s:?}: deflated {} of {}", enc.deflated, new.len());
                // All pieces at once, and in windows of one and of three (10 pieces); the blocks
                // written in groups and in one pass.
                for (width, serial) in [(usize::MAX, false), (1, true), (3, false), (3, true)] {
                    let got = deflate_following(&new, s, (&following, &enc.exceptions), (width, serial, usize::MAX), |n, f| (0..n).map(f).collect()).unwrap();
                    assert!(got == want, "{s:?} {width} {serial}");
                }
                checked += 1;
            }
        }
    }
    assert_eq!(checked, 30);
}

/// A piece size of 2^32 or more is one piece on every target (review 2, finding 8: on 32-bit
/// targets its fifth varint byte lost its top bits and the size wrapped to 0).
#[test]
fn piece_sizes_past_32_bits_are_one_piece() {
    let settings = Settings::default();
    let mut bytes = settings.to_bytes().to_vec();
    bytes.extend_from_slice(&[0, 0x80, 0x80, 0x80, 0x80, 0x10]);
    let recipe = Recipe::from_bytes(&bytes).unwrap();
    let plain: Vec<u8> = (0..200_000u32).map(|i| (i * 7 % 251) as u8).collect();
    let whole = Recipe { settings, chunks: Some(Chunks { size: plain.len(), dictionary: false }) };
    assert_eq!(deflate_recipe(&plain, recipe), deflate_recipe(&plain, whole));
}
