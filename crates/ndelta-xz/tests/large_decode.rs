//! On 32-bit targets contents past 1 GiB, which a `Vec` holds (up to `isize::MAX` bytes), are
//! decoded: grown by doubling past 1 GiB the output asked for more than that and panicked
//! ("capacity overflow") (C17).

#![cfg(target_pointer_width = "32")]
#![allow(clippy::unwrap_used, clippy::cast_possible_truncation)]

use ndelta_xz::{Params, checks, decode};

/// CRC-32 (IEEE), bit by bit: for the few bytes of an index and a footer.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 == 1 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

fn varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8 & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// An xz stream (no check) of `units` times 2 MiB of zeros, in a few hundred bytes a unit: the
/// LZMA2 chunks this crate writes for 2 MiB of zeros, again and again, each time after the
/// first with a state reset in place of the dictionary reset (the same symbols, the same
/// zeros).
fn zeros_stream(units: usize) -> Vec<u8> {
    let unit = 2 << 20;
    let one = ndelta_xz::encode(&vec![0; unit], Params { level: 0, extreme: false, check: checks::NONE, block_size: 0 }).unwrap();
    let header_len = (usize::from(one[12]) + 1) * 4;
    let (block_header, data) = (&one[12..12 + header_len], &one[12 + header_len..]);
    // The chunks up to the end marker.
    let mut at = 0;
    while data[at] != 0 {
        let control = data[at];
        assert!(control >= 0x80, "LZMA chunks");
        let packed = usize::from(u16::from_be_bytes([data[at + 3], data[at + 4]])) + 1;
        at += 5 + usize::from(control >= 0xc0) + packed;
    }
    let chunks = &data[..at];
    assert_eq!(chunks[0] & 0xe0, 0xe0, "a dictionary reset first");
    let mut out = one[..12].to_vec();
    out.extend_from_slice(block_header);
    let start = out.len();
    out.extend_from_slice(chunks);
    for _ in 1..units {
        out.push(chunks[0] & !0x20);
        out.extend_from_slice(&chunks[1..]);
    }
    out.push(0);
    let unpadded = (out.len() - 12) as u64;
    while !(out.len() - start).is_multiple_of(4) {
        out.push(0);
    }
    let index_start = out.len();
    out.push(0);
    varint(&mut out, 1);
    varint(&mut out, unpadded);
    varint(&mut out, (units * unit) as u64);
    while !(out.len() - index_start).is_multiple_of(4) {
        out.push(0);
    }
    let crc = crc32(&out[index_start..]);
    out.extend_from_slice(&crc.to_le_bytes());
    let backward = u32::try_from((out.len() - index_start) / 4 - 1).unwrap();
    let mut footer = backward.to_le_bytes().to_vec();
    footer.extend_from_slice(&[0, checks::NONE]);
    out.extend_from_slice(&crc32(&footer).to_le_bytes());
    out.extend_from_slice(&footer);
    out.extend_from_slice(b"YZ");
    out
}

/// 520 units: 1,090,519,040 bytes of zeros (1.02 GiB) from a stream of a few hundred KB, decoded
/// with no limit, and grown by half past 1 GiB, not by its chunks alone (about 1.1 GB on i686).
#[test]
fn contents_past_1_gib_are_decoded() {
    let small = zeros_stream(2);
    assert_eq!(decode(&small, usize::MAX), Some((small.len(), vec![0; 4 << 20])), "the stream as built");
    let units = 520;
    let stream = zeros_stream(units);
    let (used, plain) = decode(&stream, usize::MAX).expect("decoded");
    assert_eq!(used, stream.len());
    assert_eq!(plain.len(), units << 21);
    assert!(plain.iter().all(|&b| b == 0), "zeros");
    // By half its capacity once, not by a chunk (at most 2 MiB) at a time.
    assert!(plain.capacity() - plain.len() > 256 << 20, "{}: grown by half past 1 GiB", plain.capacity());
}
