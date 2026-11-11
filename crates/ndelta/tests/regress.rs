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
        // Coded header (separated layout, size difference zigzag 15), then the corrupt body.
        0xf6, 0x01, 0x9a, 0x00, 0x00, 0x56, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0xe6, 0xe6,
    ];
    delta.extend_from_slice(&[0xff; 61]);
    delta.extend_from_slice(&[0xe6; 9]);
    delta.extend_from_slice(&[0x00, 0x00, 0x68]);
    let pattern = b"fn main() { let x = 1; }\n";
    let base: Vec<u8> = pattern.iter().copied().cycle().take(4096).collect();
    for base in [&base[..], &[]] {
        assert!(ndelta::decode_with(base, &delta, ndelta::DecodeOptions::default().max_output(1 << 24)).is_err());
    }
}

/// A level above 4 is never larger than a lower one from the default up (it tries those),
/// and level 2 never larger than level 1 unless it took level 0's delta, which it may for decode
/// speed. Level 4 parses once and tries no lower level: it may be larger than level 3 (on 924 of
/// 3,320 tuning history pairs, most of them deltas under 100 bytes).
#[test]
fn levels_above_the_default_are_never_larger() {
    let base: Vec<u8> = (0..60_000u32)
        .flat_map(|i| format!("line {} of {}\n", i * 7 % 1013, i % 97).into_bytes())
        .collect();
    let mut new = base.clone();
    new.splice(20_000..20_500, b"inserted text ".repeat(40));
    new.truncate(new.len() - 3_000);
    let size = |level| ndelta::encode_with(&base, &new, ndelta::Options::level(level)).len();
    let sizes: Vec<usize> = (3..=ndelta::Options::MAX_LEVEL).map(size).collect();
    assert!(sizes[2] <= sizes[0].min(sizes[1]) && sizes[3] <= sizes[2], "{sizes:?}");
    assert!(size(2) <= size(1) || size(2) == size(0), "{} {} {}", size(0), size(1), size(2));
}
