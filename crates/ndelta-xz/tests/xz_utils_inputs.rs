//! The inputs of XZ Utils' compression tests (`tests/create_compress_files.c`: abc, random,
//! text), encoded at every preset, plain and extreme, single- and multithreaded: our streams
//! must be liblzma's, byte for byte.

use liblzma::stream::{Action, Check, MtStreamBuilder, Status, Stream};

fn abc() -> Vec<u8> {
    b"abc\n".repeat(12_345)
}

#[allow(clippy::cast_possible_truncation)]
fn random() -> Vec<u8> {
    let mut n = 5u32;
    let mut out = Vec::with_capacity(4 * 123_456);
    for _ in 0..123_456 {
        n = n.wrapping_mul(101_771).wrapping_add(71_777);
        out.extend_from_slice(&n.to_le_bytes());
    }
    out
}

fn text() -> Vec<u8> {
    const LOREM: [&str; 69] = [
        "Lorem", "ipsum", "dolor", "sit", "amet,", "consectetur", "adipisicing", "elit,", "sed", "do", "eiusmod",
        "tempor", "incididunt", "ut", "labore", "et", "dolore", "magna", "aliqua.", "Ut", "enim", "ad", "minim",
        "veniam,", "quis", "nostrud", "exercitation", "ullamco", "laboris", "nisi", "ut", "aliquip", "ex", "ea",
        "commodo", "consequat.", "Duis", "aute", "irure", "dolor", "in", "reprehenderit", "in", "voluptate",
        "velit", "esse", "cillum", "dolore", "eu", "fugiat", "nulla", "pariatur.", "Excepteur", "sint",
        "occaecat", "cupidatat", "non", "proident,", "sunt", "in", "culpa", "qui", "officia", "deserunt",
        "mollit", "anim", "id", "est", "laborum.",
    ];
    let mut out = Vec::new();
    for (w, word) in LOREM.iter().enumerate() {
        out.extend_from_slice(word.as_bytes());
        out.push(b' ');
        if w % 7 == 6 {
            out.push(b'\n');
        }
    }
    let mut n = 29u32;
    for _ in 0..500 {
        out.extend_from_slice(b"\n\n");
        for w in 0..LOREM.len() {
            n = n.wrapping_mul(101_771).wrapping_add(71_777);
            out.extend_from_slice(LOREM[n as usize % LOREM.len()].as_bytes());
            out.push(b' ');
            if w % 7 == 6 {
                out.push(b'\n');
            }
        }
    }
    out
}

fn liblzma(plain: &[u8], level: u8, extreme: bool, block_size: u64) -> Vec<u8> {
    let preset = u32::from(level) | if extreme { 1 << 31 } else { 0 };
    let mut stream = if block_size == 0 {
        Stream::new_easy_encoder(preset, Check::Crc64).expect("encoder")
    } else {
        MtStreamBuilder::new().preset(preset).check(Check::Crc64).block_size(block_size).threads(2).encoder().expect("encoder")
    };
    let mut out = Vec::with_capacity(plain.len() + (1 << 16));
    loop {
        if out.len() == out.capacity() {
            out.reserve(1 << 16);
        }
        let read = usize::try_from(stream.total_in()).unwrap_or(0);
        if stream.process_vec(&plain[read..], &mut out, Action::Finish).expect("encode") == Status::StreamEnd {
            return out;
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "calls liblzma (C) through FFI, which Miri cannot run")]
fn xz_utils_inputs_as_liblzma() {
    for (name, plain) in [("abc", abc()), ("random", random()), ("text", text())] {
        for level in 0..=9 {
            for extreme in [false, true] {
                for block_size in [0, 100_000] {
                    let params = ndelta_xz::Params { level, extreme, check: ndelta_xz::checks::CRC64, block_size };
                    let ours = ndelta_xz::encode(&plain, params).expect("encode");
                    assert!(ours == liblzma(&plain, level, extreme, block_size), "{name} {params:?}");
                    assert_eq!(ndelta_xz::decode(&ours, plain.len()).map(|d| d.1), Some(plain.clone()), "{name}");
                }
            }
        }
    }
}

/// Blocks of at most 5 bytes are stored without tables: the same bytes as liblzma's, at every
/// preset and block size; from 6 bytes the tables are made and counted.
#[test]
#[cfg_attr(miri, ignore = "calls liblzma (C) through FFI, which Miri cannot run")]
fn short_inputs_match_liblzma() {
    let varied = b"abcdefghijklmnop";
    let repeated = b"aaaaaaaaaaaaaaaa";
    let zeros = [0u8; 16];
    for level in 0..=9 {
        for extreme in [false, true] {
            for block_size in [0u64, 4, 8] {
                let params = ndelta_xz::Params { level, extreme, check: ndelta_xz::checks::CRC64, block_size };
                for len in 0..=5 {
                    assert!(ndelta_xz::encode_memory(len, params, 0) <= 1 << 17, "len={len} {params:?}");
                }
                if block_size != 4 {
                    assert!(ndelta_xz::encode_memory(6, params, 0) > 1 << 18, "{params:?}");
                }
                for (name, buf) in [("varied", &varied[..]), ("repeated", &repeated[..]), ("zeros", &zeros[..])] {
                    for len in 0..=16 {
                        let plain = &buf[..len];
                        let ours = ndelta_xz::encode(plain, params).expect("encode");
                        let theirs = liblzma(plain, level, extreme, block_size);
                        assert_eq!(ours, theirs, "{name} len={len} {params:?}");
                    }
                }
            }
        }
    }
}
