//! On 32-bit targets a stream past 1 GiB, which a `Vec` holds (up to `isize::MAX` bytes), is
//! kept: grown by doubling past 1 GiB it asked for more than that and panicked ("capacity
//! overflow") on one thread (C16).

#![cfg(target_pointer_width = "32")]
#![allow(clippy::unwrap_used)]

use ndelta_xz::{Params, checks, decode, encode_threads};

/// 26,000,000 blocks of one byte with SHA-256 take 52 bytes each and 2 of index: a stream of
/// 1,404,000,036 bytes (1.31 GiB), kept on one thread with no limit, and decoded (about 25 s and
/// 1.8 GB on i686).
#[test]
fn streams_past_1_gib_are_kept() {
    let count = 26_000_000;
    let plain: Vec<u8> = (0..count).map(|i: u32| u8::try_from(i % 251).unwrap()).collect();
    let params = Params { level: 0, extreme: false, check: checks::SHA256, block_size: 1 };
    let stream = encode_threads(&plain, params, (1, usize::MAX), usize::MAX).expect("kept");
    assert_eq!(stream.len(), 1_404_000_036);
    let (used, decoded) = decode(&stream, plain.len()).expect("decoded");
    assert_eq!(used, stream.len());
    assert!(decoded.iter().eq(&plain), "decoded as coded");
}
