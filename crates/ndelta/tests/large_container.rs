//! A container's base holding an xz stream of more than 1 GiB of contents is scanned on 32-bit
//! targets: the scan inflates xz streams up to what a `Vec` holds there, and the xz decoder's
//! output, grown by doubling past 1 GiB, asked for more and panicked ("capacity overflow")
//! (C17; council round 12, Opus M1).

#![cfg(all(feature = "xz", target_pointer_width = "32"))]
#![allow(clippy::unwrap_used, clippy::cast_possible_truncation)]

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
    let one = ndelta_xz::encode(&vec![0; unit], ndelta_xz::Params { level: 0, extreme: false, check: ndelta_xz::checks::NONE, block_size: 0 }).unwrap();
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
    footer.extend_from_slice(&[0, ndelta_xz::checks::NONE]);
    out.extend_from_slice(&crc32(&footer).to_le_bytes());
    out.extend_from_slice(&footer);
    out.extend_from_slice(b"YZ");
    out
}

/// A container delta scanning for xz streams (`flags` 1) and rebuilding `new_len` bytes (an
/// empty xz entry): it scans the base.
fn scan_only(new_len: u64) -> Vec<u8> {
    let mut d = vec![0x40u8];
    for v in [1, new_len, 1, 0, 1, 0, 0] {
        varint(&mut d, v);
    }
    d.push(0x50);
    d
}

/// A base of 1.02 GiB of zeros in an xz stream of a few hundred KB, scanned by a container
/// delta's decode on 32-bit (about 1.1 GB on i686): as of a base of 4 MiB.
#[test]
fn bases_past_1_gib_of_xz_contents_are_scanned() {
    let delta = scan_only(64);
    let small = ndelta::decode(&zeros_stream(2), &delta);
    let large = ndelta::decode(&zeros_stream(520), &delta);
    assert_eq!(large, small);
}
