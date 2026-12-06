//! Containers' scans on 32-bit targets past 512 MiB of base and 4/3 GiB of a stream's
//! contents: the arithmetic that counted the input's bits and charged the streams' text passed
//! 32 bits (council round 13, Sol M1, M2, Neon M1).

#![cfg(target_pointer_width = "32")]
#![allow(clippy::unwrap_used, clippy::cast_possible_truncation)]

/// One test at a time: each holds 0.6-1.5 GB, and more address space.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8 & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// A container delta (no scan flags: gzip members and zip entries) whose manifest holds one empty
/// xz entry (preset 0, no check) after `gap` raw bytes, decoding to `new_len` bytes, and whose
/// inner delta keeps what the expanded base holds after its first `removed` bytes (a splice: the
/// plain texts appended to it).
#[cfg(feature = "xz")]
fn tail_of_expanded(new_len: u64, gap: u64, removed: u64) -> Vec<u8> {
    let mut d = vec![0x40u8];
    for v in [0, new_len, 1, gap] {
        varint(&mut d, v);
    }
    d.push(1);
    for v in [0, 3] {
        varint(&mut d, v);
    }
    // The splice: its first bit set, "removed at the start" (3), something removed; the count
    // less one in Exp-Golomb (parameter 2), padding to the byte.
    let (mut bits, mut n) = (0u128, 0u32);
    let mut put = |value: u64, count: u32| {
        bits |= u128::from(value) << n;
        n += count;
    };
    put(1, 1);
    put(3, 2);
    put(1, 1);
    let value = removed - 1;
    let q = (value >> 2) + 1;
    let len = q.ilog2();
    put(0, len);
    put(1, 1);
    for k in 0..len {
        put(q >> k & 1, 1);
    }
    put(value & 3, 2);
    d.extend_from_slice(&bits.to_le_bytes()[..n.div_ceil(8) as usize]);
    d
}

/// A gzip member of one stored block holding `text`.
#[cfg(feature = "xz")]
fn gzip_member(text: &[u8]) -> Vec<u8> {
    let mut m = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3, 1];
    let len = text.len() as u16;
    m.extend_from_slice(&len.to_le_bytes());
    m.extend_from_slice(&(!len).to_le_bytes());
    m.extend_from_slice(text);
    // The CRC and size are not checked by the scan.
    m.extend_from_slice(&[0; 8]);
    m
}

/// A base whose first stream, a small gzip member, is followed by more than 512 MiB: the member
/// is found and expanded as in a base of 1 MiB. The scan inflates the rest of the data from the
/// member on, and the inflater's bit position (8 times the input's bytes in a `usize`) passed 32
/// bits (a panic with overflow checks, else the member was taken as cut short and skipped, and
/// a valid delta failed; council round 13, Sol M2, Neon M1). About 0.6 GB.
#[cfg(feature = "xz")]
#[test]
fn bases_past_512_mib_keep_their_first_deflate_stream() {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // The text: its last 3 bytes the xz entry's parameters.
    let mut text = b"the plain text of a small gzip member at the start of a large base".repeat(4);
    text.extend_from_slice(&[0, 0, 0]);
    let member = gzip_member(&text);
    let decode = |after: usize| {
        let mut base = vec![0u8; member.len() + after];
        base[..member.len()].copy_from_slice(&member);
        // The expanded base is the base and then the member's text: the inner delta keeps the
        // text. The new data: the text but the parameters, then the xz stream rebuilt.
        let gap = (text.len() - 3) as u64;
        (1..400).find_map(|xz| ndelta::decode(&base, &tail_of_expanded(gap + xz, gap, base.len() as u64)).ok())
    };
    let small = decode(1 << 20).expect("the delta as built");
    assert_eq!(small[..text.len() - 3], text[..text.len() - 3]);
    assert_eq!(decode((1 << 29) + (1 << 20)), Some(small));
}

/// A base holding a zstd frame (no content size) of 1,408 MiB of zeros is scanned: the scan
/// charged three times each stream's plain text before saturating, which passed 32 bits (a
/// panic with overflow checks; council round 13, Sol M1). About 1.5 GB.
#[cfg(feature = "zstd")]
#[test]
fn bases_past_1_33_gib_of_zstd_contents_are_scanned() {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // A frame of RLE blocks of 128 KiB of zeros: no content size, no checksum.
    let frame = |blocks: usize| {
        let mut f = vec![0x28, 0xb5, 0x2f, 0xfd, 0, 0x70];
        for k in 0..blocks {
            let last = u32::from(k + 1 == blocks);
            f.extend_from_slice(&(last | 1 << 1 | (128 << 10) << 3).to_le_bytes()[..3]);
            f.push(0);
        }
        f
    };
    // Scan for zstd frames.
    let mut delta = vec![0x40u8];
    for v in [64, 64, 1, 0, 1, 0, 0] {
        varint(&mut delta, v);
    }
    delta.push(0x50);
    let small = ndelta::decode(&frame(32), &delta);
    let large = ndelta::decode(&frame(1408 * 8), &delta);
    assert_eq!(large, small);
}
