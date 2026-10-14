//! Regression cases found while developing.

#![allow(clippy::unwrap_used)]

fn check(base: &[u8], new: &[u8]) {
    let delta = ndelta::encode(base, new);
    let back = ndelta::decode(base, &delta).unwrap();
    assert!(
        back == new,
        "roundtrip failed: base {} new {}",
        base.len(),
        new.len()
    );
}

#[test]
fn x_run() {
    check(b"", &vec![b'x'; 70000]);
    check(b"abc", &vec![b'x'; 70000]);
}

#[test]
fn zero_runs() {
    check(&vec![0; 1000], &vec![0; 100_000]);
}

#[test]
fn counter_runs() {
    let mut runs = Vec::new();
    for i in 0..5000u32 {
        runs.extend_from_slice(&i.to_le_bytes());
    }
    check(&runs[..1000], &runs);
}

/// A corrupt literal run long enough to overflow the literal count (decode fuzzer).
#[test]
fn overflowing_literal_run() {
    let mut delta = vec![
        0x42, 0x7a, 0x9a, 0x00, 0x00, 0x56, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0xe6, 0xe6,
    ];
    delta.extend_from_slice(&[0xff; 61]);
    delta.extend_from_slice(&[0xe6; 9]);
    delta.extend_from_slice(&[0x00, 0x00, 0x68]);
    let pattern = b"fn main() { let x = 1; }\n";
    let base: Vec<u8> = pattern.iter().copied().cycle().take(4096).collect();
    for base in [&base[..], &[]] {
        assert!(ndelta::decode_with_limit(base, &delta, 1 << 24).is_err());
    }
}
