//! On 32-bit targets streams past 1 GiB of plain text, or of their own, which a `Vec` holds
//! (up to `isize::MAX` bytes), are inflated and made: grown by doubling past 1 GiB the output
//! asked for more than that and panicked ("capacity overflow") (C17; council round 12, Sol M3,
//! Neon M1, L2).

#![cfg(target_pointer_width = "32")]
#![allow(clippy::unwrap_used, clippy::cast_possible_truncation)]

use ndelta_deflate::inflate::inflate;
use ndelta_deflate::zlib::{Chunks, Recipe, Settings, deflate, deflate_recipe_bounded};

/// One test at a time: each holds about 1.1 GB, and more address space.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The tests' plain text: 1,090,519,040 bytes (1.02 GiB).
const LEN: usize = 520 << 21;

/// Bits written least significant first; Huffman codes given most significant bit first.
struct Bits {
    out: Vec<u8>,
    buf: u64,
    n: u32,
}

impl Bits {
    fn put(&mut self, value: u32, count: u32) {
        self.buf |= u64::from(value) << self.n;
        self.n += count;
        while self.n >= 8 {
            self.out.push(self.buf as u8);
            self.buf >>= 8;
            self.n -= 8;
        }
    }

    fn code(&mut self, code: u32, count: u32) {
        self.put(code.reverse_bits() >> (32 - count), count);
    }
}

/// A deflate stream of a zero and `copies` copies of 258 bytes one back, in one block of fixed
/// codes (13 bits a copy).
fn zeros_stream(copies: usize) -> Vec<u8> {
    let mut b = Bits { out: Vec::with_capacity(copies * 13 / 8 + 8), buf: 0, n: 0 };
    // The last block, fixed codes.
    b.put(1, 1);
    b.put(1, 2);
    // Literal 0: 0x30 in 8 bits.
    b.code(0x30, 8);
    for _ in 0..copies {
        // Length 258 (symbol 285: 0xc5 in 8 bits), distance 1 (code 0 in 5 bits).
        b.code(0xc5, 8);
        b.code(0, 5);
    }
    // The block's end (256: 0 in 7 bits).
    b.code(0, 7);
    b.put(0, 7);
    b.out
}

/// 1.02 GiB of zeros from a stream of 6.9 MB, inflated with no limit.
#[test]
fn plain_text_past_1_gib_is_inflated() {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(*inflate(&zeros_stream(3), usize::MAX).unwrap().plain, [0; 775], "the stream as built");
    let copies = (LEN - 1).div_ceil(258);
    let stream = zeros_stream(copies);
    let inflated = inflate(&stream, usize::MAX).expect("inflated");
    assert_eq!(inflated.consumed, stream.len());
    assert_eq!(inflated.plain.len(), 1 + copies * 258);
    assert!(inflated.plain.iter().all(|&b| b == 0));
}

/// The stored blocks of a level-0 stream (each piece's ending with an empty one): their plain
/// text's length, all of it zeros, and whether the stream ends with the last one.
fn stored_zeros(stream: &[u8]) -> (usize, bool) {
    let (mut at, mut len) = (0, 0);
    loop {
        let Some(&head) = stream.get(at) else { return (len, false) };
        assert_eq!(head & 6, 0, "stored blocks only");
        let size = usize::from(u16::from_le_bytes([stream[at + 1], stream[at + 2]]));
        assert_eq!(u16::from_le_bytes([stream[at + 3], stream[at + 4]]), !(size as u16));
        assert!(stream[at + 5..at + 5 + size].iter().all(|&b| b == 0));
        len += size;
        at += 5 + size;
        if head & 1 == 1 {
            return (len, at == stream.len());
        }
    }
}

/// A level-0 stream of 1.02 GiB of zeros in pieces of 1 MiB (each one's bytes appended to the
/// stream) with no limit, and in one piece: made (the zeros are not written before: address
/// space only).
#[test]
fn stored_streams_past_1_gib_are_made() {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let plain = vec![0u8; LEN];
    let settings = Settings { level: 0, ..Settings::default() };
    let recipe = Recipe { settings, chunks: Some(Chunks { size: 1 << 20, dictionary: false }) };
    let stream = deflate_recipe_bounded(&plain, recipe, usize::MAX).expect("made");
    assert_eq!(stored_zeros(&stream), (LEN, true));
    drop(stream);
    let stream = deflate(&plain, settings);
    assert_eq!(stored_zeros(&stream), (LEN, true));
}
