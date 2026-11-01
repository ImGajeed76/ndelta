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

#[test]
fn libzstd_frames_decode() {
    for data in samples() {
        for level in [-5, 1, 3, 7, 12, 19, 22] {
            for (checksum, window_log) in [(true, 0), (false, 10), (true, 17)] {
                let frame = compress(&data, level, checksum, window_log);
                let back = ndelta_zstd::decode(&frame, data.len()).unwrap();
                assert!(back == data, "level {level} checksum {checksum} window {window_log}");
            }
        }
    }
}

#[test]
fn damaged_frames_fail_cleanly() {
    let data = samples().swap_remove(5);
    let frame = compress(&data, 19, true, 0);
    for cut in (0..frame.len()).step_by(997) {
        assert!(ndelta_zstd::decode(&frame[..cut], data.len()).is_err());
    }
    for at in (4..frame.len()).step_by(331) {
        let mut bad = frame.clone();
        bad[at] ^= 0x41;
        let _ = ndelta_zstd::decode(&bad, data.len());
    }
    assert_eq!(ndelta_zstd::decode(&frame, data.len() - 1), Err(ndelta_zstd::Error::TooLarge));
}

/// A frame whose header declares more content than its blocks could hold is refused before
/// anything is reserved, also without an output limit (fuzzing: a 2^55-byte reservation).
#[test]
fn impossible_content_size_is_refused() {
    let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0xe0];
    frame.extend_from_slice(&(1u64 << 50).to_le_bytes());
    // One last raw block of one byte.
    frame.extend_from_slice(&[0x09, 0x00, 0x00, b'x']);
    assert!(ndelta_zstd::decode_after(&[], &frame, usize::MAX).is_err());
}
