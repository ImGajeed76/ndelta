//! Frames written by libzstd (every level, several window, block and checksum settings) decode
//! to their input; damaged frames fail without panicking.

#![allow(clippy::unwrap_used, clippy::cast_possible_truncation)]

fn samples() -> Vec<Vec<u8>> {
    let text = include_bytes!("../src/block.rs").repeat(20);
    let mut x = 7u32;
    let noise: Vec<u8> = (0..300_000)
        .map(|_| {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (x >> 16) as u8
        })
        .collect();
    let mixed: Vec<u8> = text.iter().zip(noise.iter().cycle()).enumerate().map(|(i, (&t, &n))| if i % 97 < 5 { n } else { t }).collect();
    vec![Vec::new(), b"a".to_vec(), b"abc".repeat(1000), text.clone(), noise, mixed, vec![0; 1 << 20]]
}

fn compress(data: &[u8], level: i32, checksum: bool, window_log: u32) -> Vec<u8> {
    let mut c = zstd::bulk::Compressor::new(level).unwrap();
    c.include_checksum(checksum).unwrap();
    if window_log > 0 {
        c.set_parameter(zstd::zstd_safe::CParameter::WindowLog(window_log)).unwrap();
    }
    c.compress(data).unwrap()
}

fn assert_bytes_eq(got: &[u8], want: &[u8], context: &str) {
    if got == want {
        return;
    }
    let at = got.iter().zip(want).position(|(a, b)| a != b).unwrap_or(got.len().min(want.len()));
    let got_slice = &got[at..got.len().min(at + 16)];
    let want_slice = &want[at..want.len().min(at + 16)];
    panic!(
        "{context}: bytes differ at offset {at} (got {} B, want {} B; got {got_slice:02x?}, want {want_slice:02x?})",
        got.len(),
        want.len()
    );
}

#[test]
#[cfg_attr(miri, ignore = "calls libzstd (C) through FFI, which Miri cannot run")]
fn libzstd_frames_decode() {
    for data in samples() {
        for level in [-5, 1, 3, 7, 12, 19, 22] {
            for (checksum, window_log) in [(true, 0), (false, 10), (true, 17)] {
                let frame = compress(&data, level, checksum, window_log);
                let back = ndelta_zstd::decode(&frame, data.len()).unwrap();
                assert_bytes_eq(&back, &data, &format!("level {level} checksum {checksum} window {window_log}"));
            }
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "calls libzstd (C) through FFI, which Miri cannot run")]
fn damaged_frames_fail_cleanly() {
    let data = samples().swap_remove(5);
    let frame = compress(&data, 19, true, 0);
    for cut in (0..frame.len()).step_by(997) {
        assert!(ndelta_zstd::decode(&frame[..cut], data.len()).is_err(), "cut {cut} decoded");
    }
    for at in (4..frame.len()).step_by(331) {
        let mut bad = frame.clone();
        bad[at] ^= 0x41;
        assert!(ndelta_zstd::decode(&bad, data.len()).is_err(), "bit flip at {at} decoded");
    }
    // Flipping any byte of the trailing 4-byte XXH64 content checksum must return Error::Checksum.
    for offset in 1..=4 {
        let mut bad = frame.clone();
        let idx = bad.len() - offset;
        bad[idx] ^= 0x01;
        assert_eq!(ndelta_zstd::decode(&bad, data.len()), Err(ndelta_zstd::Error::Checksum));
    }
    assert_eq!(ndelta_zstd::decode(&frame, data.len() - 1), Err(ndelta_zstd::Error::TooLarge));
}

/// `after_size` accepts only the canonical single-segment, no-checksum, minimal-width frame
/// header descriptor that `compress_after` writes.
#[test]
fn after_size_checks_frame_header_descriptor() {
    let data = b"hello zstd after frame";
    let frame = ndelta_zstd::compress_after(&[], data, 16).unwrap();
    assert_eq!(ndelta_zstd::after_size(&frame), Ok(data.len() as u64));
    // Checksum flag set (bit 2) -> rejected.
    let mut with_checksum = frame.clone();
    with_checksum[4] |= 0x04;
    assert_eq!(ndelta_zstd::after_size(&with_checksum), Err(ndelta_zstd::Error::Corrupt));
    // Non-minimal content-size field (4-byte field encoding 0: descriptor 0xa0) -> rejected.
    let non_minimal = [0x28, 0xb5, 0x2f, 0xfd, 0xa0, 0, 0, 0, 0, 0x01, 0, 0];
    assert_eq!(ndelta_zstd::after_size(&non_minimal), Err(ndelta_zstd::Error::Corrupt));
    // Reserved bit set (bit 3) -> rejected.
    let mut reserved = frame.clone();
    reserved[4] |= 0x08;
    assert_eq!(ndelta_zstd::after_size(&reserved), Err(ndelta_zstd::Error::Corrupt));
    // Non-single-segment frame with explicit window descriptor (descriptor 0x40) -> rejected.
    let multi_seg = [0x28, 0xb5, 0x2f, 0xfd, 0x40, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00];
    assert_eq!(ndelta_zstd::after_size(&multi_seg), Err(ndelta_zstd::Error::Corrupt));
}

/// A frame whose header declares more content than its blocks could hold is refused before
/// anything is reserved, also without an output limit (fuzzing: a 2^55-byte reservation).
#[test]
fn impossible_content_size_is_refused() {
    // 1 GiB fits in `usize` on both 32-bit and 64-bit: must reject as Corrupt without reserving.
    let mut frame30 = vec![0x28, 0xb5, 0x2f, 0xfd, 0xa0];
    frame30.extend_from_slice(&(1u32 << 30).to_le_bytes());
    frame30.extend_from_slice(&[0x09, 0x00, 0x00, b'x']);
    assert_eq!(ndelta_zstd::decode_after(&[], &frame30, usize::MAX), Err(ndelta_zstd::Error::Corrupt));

    // 2^50 exceeds `usize::MAX` on 32-bit (TooLarge) and exceeds the single-block content on 64-bit (Corrupt).
    let mut frame50 = vec![0x28, 0xb5, 0x2f, 0xfd, 0xe0];
    frame50.extend_from_slice(&(1u64 << 50).to_le_bytes());
    frame50.extend_from_slice(&[0x09, 0x00, 0x00, b'x']);
    let expected = if usize::BITS >= 64 { ndelta_zstd::Error::Corrupt } else { ndelta_zstd::Error::TooLarge };
    assert_eq!(ndelta_zstd::decode_after(&[], &frame50, usize::MAX), Err(expected));
}
