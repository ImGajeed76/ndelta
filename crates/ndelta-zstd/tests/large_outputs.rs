//! On 32-bit targets frames past 1 GiB of contents, which a `Vec` holds (up to `isize::MAX`
//! bytes), are decoded, and made: grown by doubling past 1 GiB the output asked for more than
//! that and panicked ("capacity overflow") (C17; council round 12, Opus M1, Sol M2, Neon M1).

#![cfg(target_pointer_width = "32")]
#![allow(clippy::unwrap_used, clippy::cast_possible_truncation)]

use ndelta_zstd::{Libzstd, compress_stream, decode};

/// One test at a time: each holds about 1.1 GB, and more address space.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Bytes past 1 GiB the tests' contents take: 1,090,519,040 in all (1.02 GiB).
const LEN: usize = 520 << 21;

const MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

/// A block header: the last one or not, its type (0 raw, 1 RLE, 2 compressed), its size.
fn block_header(last: bool, kind: u32, size: usize) -> [u8; 3] {
    let h = u32::from(last) | kind << 1 | u32::try_from(size).unwrap() << 3;
    [h as u8, (h >> 8) as u8, (h >> 16) as u8]
}

/// A frame of `len` bytes `byte` in RLE blocks of 128 KiB, its size not given (as the zstd
/// tool writes from a pipe) or given (4 bytes, single segment), no checksum.
fn rle_frame(len: usize, byte: u8, sized: bool) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    if sized {
        out.push(0xa0);
        out.extend_from_slice(&u32::try_from(len).unwrap().to_le_bytes());
    } else {
        // An 8 MiB window.
        out.extend_from_slice(&[0x00, 0x68]);
    }
    let mut left = len;
    loop {
        let size = left.min(128 << 10);
        left -= size;
        out.extend_from_slice(&block_header(left == 0, 1, size));
        out.push(byte);
        if left == 0 {
            return out;
        }
    }
}

/// Contents past 1 GiB in RLE blocks of a frame without its size: decoded.
#[test]
fn rle_blocks_past_1_gib_are_decoded() {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let frame = rle_frame(LEN, 7, false);
    let plain = decode(&frame, usize::MAX).expect("decoded");
    assert_eq!(plain.len(), LEN);
    assert!(plain.iter().all(|&b| b == 7));
}

/// Contents past 1 GiB in compressed blocks of a frame without its size: the one compressed
/// block this crate writes first for 128 KiB of one byte (a literal and a match a byte back),
/// again and again (the same sequence each time).
#[test]
fn compressed_blocks_past_1_gib_are_decoded() {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let one = compress_stream(&vec![b'a'; 128 << 10], 3, Libzstd::V1_5_7).unwrap();
    // Magic, descriptor, window: then the first block.
    assert_eq!(one[4] & 0xe7, 0x04, "a checksum, no size or dictionary");
    let h = u32::from(one[6]) | u32::from(one[7]) << 8 | u32::from(one[8]) << 16;
    assert_eq!((h >> 1) & 3, 2, "compressed");
    let body = &one[9..9 + (h >> 3) as usize];
    let frame = |count: usize| {
        let mut out = MAGIC.to_vec();
        out.extend_from_slice(&[0x00, 0x68]);
        for k in 0..count {
            out.extend_from_slice(&block_header(k + 1 == count, 2, body.len()));
            out.extend_from_slice(body);
        }
        out
    };
    let unit = decode(&frame(1), usize::MAX).expect("one block").len();
    assert_eq!(decode(&frame(3), usize::MAX), Ok(vec![b'a'; 3 * unit]), "the frame as built");
    let count = LEN.div_ceil(unit);
    let plain = decode(&frame(count), usize::MAX).expect("decoded");
    assert_eq!(plain.len(), count * unit);
    assert!(plain.iter().all(|&b| b == b'a'));
}

/// A frame of known size after contents past 1 GiB: room for it is made (as for the frame
/// before, by half the contents where doubling cannot), not refused as too large.
#[test]
fn sized_frames_past_1_gib_are_decoded() {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut data = rle_frame(LEN, 1, true);
    data.extend_from_slice(&rle_frame(10, 2, true));
    let plain = decode(&data, usize::MAX).expect("decoded");
    assert_eq!(plain.len(), LEN + 10);
    assert!(plain[..LEN].iter().all(|&b| b == 1) && plain[LEN..] == [2; 10]);
}

/// A frame past 1 GiB (1.07 GiB of noise at level 3) made on one thread with no limit, and
/// decoded as made.
#[test]
#[ignore = "about 2.3 GB (10 s) on i686: run explicitly"]
fn frames_past_1_gib_are_made() {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let noise = |len: usize| {
        let mut x = 0x9e37_79b9_7f4a_7c15_u64;
        (0..len).map(move |_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()[3]
        })
    };
    let len = 1100 << 20;
    let plain: Vec<u8> = noise(len).collect();
    let mut frame = compress_stream(&plain, 3, Libzstd::V1_5_7).expect("made");
    drop(plain);
    // Its room given back: the decode's output needs the address space.
    frame.shrink_to_fit();
    assert!(frame.len() > 1 << 30, "{}", frame.len());
    let decoded = decode(&frame, usize::MAX).expect("decoded");
    assert_eq!(decoded.len(), len);
    assert!(decoded.iter().copied().eq(noise(len)), "decoded as made");
}

/// 1,782,579,200 bytes (1.66 GiB) in RLE blocks of a frame without its size, decoded with their
/// output grown towards what a `Vec` holds, not by a block at a time: growth by half asked past
/// 4/3 GiB for more than a `Vec` holds (and musl's `malloc` refuses 2 GiB less 4 KiB), so each
/// block reallocated, which copies the output where `realloc` does (council round 13, Opus L1,
/// Sol L3, Neon L1). About 1.8 GB.
#[test]
fn contents_past_1_5_gib_grow_by_more_than_a_block() {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let len = 850 << 21;
    let plain = decode(&rle_frame(len, 7, false), usize::MAX).expect("decoded");
    assert_eq!(plain.len(), len);
    assert!(plain.iter().all(|&b| b == 7));
    assert!(plain.capacity() - plain.len() > 8 << 20, "{}: grown by a block at a time", plain.capacity());
}
