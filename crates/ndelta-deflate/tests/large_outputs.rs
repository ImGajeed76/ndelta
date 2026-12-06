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

/// 1,782,579,201 bytes of zeros (1.66 GiB) from a stream of 11 MB, inflated with their output
/// grown towards what a `Vec` holds, not by its steps of at most 1 MiB: growth by half asked past
/// 4/3 GiB for more than a `Vec` holds (and musl's `malloc` refuses 2 GiB less 4 KiB), so each
/// step reallocated, which copies the output where `realloc` does (council round 13, Opus L1,
/// Sol L3, Neon L1). About 1.8 GB.
#[test]
fn plain_text_past_1_5_gib_grows_by_more_than_a_step() {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let copies = (850 << 21) / 258;
    let inflated = inflate(&zeros_stream(copies), usize::MAX).expect("inflated");
    let plain = inflated.plain.into_owned();
    assert_eq!(plain.len(), 1 + copies * 258);
    assert!(plain.iter().all(|&b| b == 0));
    assert!(plain.capacity() - plain.len() > 8 << 20, "{}: grown by a step at a time", plain.capacity());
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

/// A stored stream of `blocks` full stored blocks (65,535 zeros each), the last marked last: its
/// headers written into zeros (address space but for them).
fn stored_stream(blocks: usize) -> Vec<u8> {
    let mut s = vec![0u8; blocks * (5 + 65_535)];
    for k in 0..blocks {
        let at = k * (5 + 65_535);
        s[at] = u8::from(k + 1 == blocks);
        s[at + 1..at + 5].copy_from_slice(&[0xff, 0xff, 0, 0]);
    }
    s
}

/// A stored stream of more than 512 MiB is inflated: the input's bit position, 8 times its
/// bytes in a `usize`, passed 32 bits there (it panicked with overflow checks, else wrapped and
/// the stream was taken as cut short or read from the wrong place; council round 13, Sol M2,
/// Neon M1).
#[test]
fn stored_streams_past_512_mib_are_inflated() {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let blocks = (1 << 29) / 65_535 + 2;
    let stream = stored_stream(blocks);
    assert!(stream.len() > 1 << 29);
    let packed = ndelta_deflate::inflate::inflate_packed(&stream, usize::MAX).expect("packed");
    assert_eq!(packed.len(), blocks);
    assert!(packed.iter().all(|&t| t == ndelta_deflate::inflate::STORED | 65_535));
    let inflated = inflate(&stream, usize::MAX).expect("inflated");
    assert_eq!(inflated.consumed, stream.len());
    assert_eq!(inflated.plain.len(), blocks * 65_535);
    assert!(inflated.plain.iter().all(|&b| b == 0));
}

impl Bits {
    /// `count` (a multiple of 8) zero bits.
    fn zeros(&mut self, count: usize) {
        assert!(count.is_multiple_of(8) && count > 0);
        if self.n > 0 {
            self.out.push(self.buf as u8);
            self.buf = 0;
            self.out.resize(self.out.len() + count / 8 - 1, 0);
        } else {
            self.out.resize(self.out.len() + count / 8, 0);
        }
    }
}

/// A deflate stream of `literals` (a multiple of 8) zero bytes in one dynamic block whose
/// literal 0 and end code take a bit each (no distance code), then an empty stored block,
/// the last: one bit a literal, and an entry more than the text for the packed tokens.
fn literals_stream(literals: usize) -> Vec<u8> {
    let mut b = Bits { out: Vec::with_capacity(literals / 8 + 64), buf: 0, n: 0 };
    // A dynamic block, not the last: 257 literal/length codes, 1 distance code, 18 code-length
    // codes.
    b.put(0, 1);
    b.put(2, 2);
    b.put(0, 5);
    b.put(0, 5);
    b.put(14, 4);
    // The code-length code: 18 in 1 bit (0), 0 and 1 in 2 bits (10, 11), in the order sent:
    // 16 17 18 0 8 7 9 6 10 5 11 4 12 3 13 2 14 1.
    for len in [0, 0, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2] {
        b.put(len, 3);
    }
    // Lengths: literal 0 one bit, 1-255 none (18: 138 zeros, then 117), 256 one bit, the
    // distance code none.
    b.code(3, 2);
    b.code(0, 1);
    b.put(127, 7);
    b.code(0, 1);
    b.put(106, 7);
    b.code(3, 2);
    b.code(2, 2);
    // The literals (code 0), then the end (code 1).
    b.zeros(literals);
    b.code(1, 1);
    // The last block, stored and empty.
    b.put(1, 1);
    b.put(0, 2);
    let pad = (8 - b.n % 8) % 8;
    b.put(0, pad);
    b.put(0, 16);
    b.put(0xffff, 16);
    assert_eq!(b.n, 0);
    b.out
}

/// Packed tokens past 1 GiB are kept: 2^28 literals (the container's most text a stream) and an
/// empty stored block take 2^28 + 1 entries of 4 bytes, and the vector grown by doubling asked
/// for 2 GiB ("capacity overflow"; council round 13, Opus L2, Sol L2).
#[test]
fn packed_tokens_past_1_gib_are_kept() {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let small = ndelta_deflate::inflate::inflate_packed(&literals_stream(1000), 1000).expect("the stream as built");
    assert_eq!((small.len(), small[..1000].iter().all(|&t| t == 0), small[1000]), (1001, true, ndelta_deflate::inflate::STORED));
    let stream = literals_stream(1 << 28);
    let packed = ndelta_deflate::inflate::inflate_packed(&stream, 1 << 28).expect("packed");
    assert_eq!(packed.len(), (1 << 28) + 1);
    assert_eq!(packed[1 << 28], ndelta_deflate::inflate::STORED);
    assert!(packed[..1 << 28].iter().all(|&t| t == 0));
}

/// A recording inflate keeps a record of every block: 2^24 + 1 empty blocks of fixed codes (10
/// bits each) take more than 1 GiB of records, and the vector grown by doubling asked for more
/// than a `Vec` holds ("capacity overflow"; council round 13, Sol L2).
#[test]
fn block_records_past_1_gib_are_kept() {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let size = size_of::<ndelta_deflate::inflate::Block>();
    assert!((64..128).contains(&size), "{size}: doubling 2^24 records passes isize::MAX");
    let count = (1 << 24) + 1;
    let mut b = Bits { out: Vec::with_capacity(count * 10 / 8 + 8), buf: 0, n: 0 };
    for k in 0..count {
        // Last or not, fixed codes, the end code (7 zero bits).
        b.put(u32::from(k + 1 == count) | 1 << 1, 10);
    }
    let pad = (8 - b.n % 8) % 8;
    b.put(0, pad);
    let stream = ndelta_deflate::inflate::inflate_tokens(&b.out, 0).expect("recorded");
    assert_eq!(stream.blocks.len(), count);
    assert!(stream.blocks.last().is_some_and(|b| b.last && b.plain.is_empty()));
}

/// Recorded tokens past 1.5 GiB are kept: 2^28 + 8 literals take that many tokens of 6 bytes,
/// and the vector grown by doubling asked for 3 GiB ("capacity overflow"; council round 13,
/// Sol L2). About 1.8 GB.
#[test]
fn recorded_tokens_past_1_5_gib_are_kept() {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let literals = (1 << 28) + 8;
    let stream = ndelta_deflate::inflate::inflate_tokens(&literals_stream(literals), usize::MAX).expect("recorded");
    assert_eq!(stream.tokens.len(), literals);
    assert_eq!(stream.plain.len(), literals);
    assert!(stream.tokens.iter().all(|&t| t == ndelta_deflate::inflate::Token::Literal(0)));
}

/// The corrections of a stored stream of 3 full stored blocks of zeros, and of 16,400 (made
/// by `correct::corrections_inflated` on x86-64).
#[cfg(feature = "correct")]
const STORED_CORRECTIONS: [&[u8]; 2] = [
    &[0x01, 0x09, 0x09, 0x0f, 0x09, 0x0f, 0xff, 0xb0, 0x04, 0x83, 0x9b, 0x4c, 0xa0, 0x00, 0x00],
    &[
        0x01, 0x09, 0x09, 0x0f, 0x09, 0x0f, 0xff, 0xb0, 0x04, 0x81, 0x0f, 0xfc, 0xfe, 0xfc, 0x40, 0x4c, 0xcf, 0x9c, 0xd2, 0xfb,
        0x31, 0xfb, 0x27, 0xf9, 0xd4, 0x65, 0xf1, 0x57, 0x4c, 0x1b, 0xce, 0x3c, 0x52, 0x34, 0x64, 0x8d, 0x3d, 0x0d, 0x82, 0x62,
        0xf1, 0xb2, 0x06, 0x32, 0xa4, 0x27, 0x1e, 0xf6, 0xf8, 0xa2, 0x2c, 0xee, 0x1e, 0xf6, 0xf8, 0xa2, 0x2c, 0xee, 0x1e, 0xf6,
        0xf8, 0xa2, 0x2c, 0xee, 0x1e, 0xf6, 0xf8, 0xa2, 0x2c, 0xee, 0x1e, 0xf7, 0x1d, 0xbc, 0x29, 0x05, 0x65, 0x00,
    ],
];

/// A stream rebuilt from corrections past 1 GiB is kept: its stored blocks were appended to a
/// writer grown by doubling, which past 1 GiB asked for more than a `Vec` holds ("capacity
/// overflow"; council round 13, Sol L1, Neon L3; C17 open item 3). The plain text is not
/// written (address space only); the stream is, about 1.1 GB.
#[cfg(feature = "correct")]
#[test]
fn corrected_streams_past_1_gib_are_rebuilt() {
    use ndelta_deflate::correct::rebuild;
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(rebuild(&vec![0; 3 * 65_535], STORED_CORRECTIONS[0]), Ok(stored_stream(3)), "the corrections as made");
    let blocks = 16_400;
    let rebuilt = rebuild(&vec![0; blocks * 65_535], STORED_CORRECTIONS[1]).expect("rebuilt");
    assert_eq!(rebuilt.len(), blocks * 65_540);
    assert_eq!(stored_zeros(&rebuilt), (blocks * 65_535, true));
}
