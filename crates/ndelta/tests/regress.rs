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
