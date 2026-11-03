//! Stored deltas (`tests/data/golden`): each decodes to its new data, and today's encoder writes
//! exactly those bytes, so a change to the format (or to what the encoder chooses) shows up
//! here. After an intended change, rewrite them with `NDELTA_BLESS=1 cargo test --test golden`
//! and say why in the commit.

#![allow(clippy::unwrap_used, clippy::cast_possible_truncation)]

use std::path::PathBuf;

/// Deterministic text: lines of words from a small vocabulary.
fn text(seed: u64, lines: usize) -> Vec<u8> {
    let words = ["let", "value", "count", "fn", "return", "if", "else", "result", "name", "index", "{", "}", "=", ";"];
    let mut state = seed;
    let mut out = Vec::new();
    for _ in 0..lines {
        for _ in 0..6 {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            out.extend_from_slice(words[(state >> 40) as usize % words.len()].as_bytes());
            out.push(b' ');
        }
        out.push(b'\n');
    }
    out
}

/// Deterministic bytes with structure (a little-endian counter table and noise).
fn binary(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed;
    (0..len)
        .map(|i| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            if i % 8 < 4 { ((i / 8) >> (8 * (i % 8))) as u8 } else { (state >> 56) as u8 }
        })
        .collect()
}

/// The cases: name, base, new.
fn cases() -> Vec<(&'static str, Vec<u8>, Vec<u8>)> {
    let base = text(1, 700);
    let mut one = base.clone();
    one[5000] = b'#';
    let mut append = base.clone();
    append.extend_from_slice(b"a new last line\n");
    let mut edits = base.clone();
    for at in [800, 4000, 9000, 15000] {
        edits.splice(at..at + 12, b"edited words".iter().copied());
    }
    let mut moved = base[6000..].to_vec();
    moved.extend_from_slice(&base[..6000]);
    moved.extend_from_slice(&text(2, 40));
    let bin = binary(3, 30_000);
    let mut bin_new = bin.clone();
    for k in (0..bin_new.len()).step_by(997) {
        bin_new[k] ^= 0x55;
    }
    bin_new.extend_from_slice(&binary(4, 2000));
    vec![
        ("one-char", base.clone(), one),
        ("append", base.clone(), append),
        ("edits", base.clone(), edits),
        ("moved", base.clone(), moved),
        ("binary", bin, bin_new),
        ("empty-base", Vec::new(), text(5, 60)),
        ("identical", base.clone(), base),
    ]
}

fn golden(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/golden").join(name)
}

/// The stored delta `name`: checked against `delta` (or written, when blessing).
fn check(name: &str, delta: &[u8]) -> Vec<u8> {
    let path = golden(name);
    if std::env::var_os("NDELTA_BLESS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, delta).unwrap();
    }
    let stored = std::fs::read(&path).unwrap_or_else(|e| panic!("{name}: {e} (bless with NDELTA_BLESS=1)"));
    assert!(
        stored == delta,
        "{name}: the encoder now writes {} bytes where {} are stored: the format or the encoder's choices changed (if intended: NDELTA_BLESS=1)",
        delta.len(),
        stored.len()
    );
    stored
}

#[test]
fn stored_deltas_decode_and_are_written_again() {
    for (name, base, new) in cases() {
        for level in 0..=ndelta::Options::MAX_LEVEL {
            let options = ndelta::Options::level(level).threads(1);
            let delta = ndelta::encode_with(&base, &new, options);
            let stored = check(&format!("{name}-{level}.delta"), &delta);
            assert_eq!(ndelta::decode(&base, &stored).unwrap(), new, "{name} level {level}");
        }
    }
}

#[test]
fn stored_history_deltas_decode_and_are_written_again() {
    let v0 = text(7, 200);
    let mut v1 = v0.clone();
    v1.splice(2000..2010, b"changed!!!".iter().copied());
    let mut theirs = v0.clone();
    theirs.extend_from_slice(&text(8, 30));
    let mut merged = v1.clone();
    merged.extend_from_slice(&text(8, 30));
    let versions = [v0.clone(), v1.clone(), theirs, merged, v0];
    let mut chain = ndelta::Chain::new(ndelta::Options::default().threads(1));
    for (k, v) in versions.iter().enumerate() {
        let delta = chain.push(v);
        let stored = check(&format!("history-{k}.delta"), &delta);
        let history: Vec<ndelta::Version> = versions[..k].iter().map(|d| ndelta::Version::Data(d)).collect();
        assert_eq!(ndelta::decode(&history, &stored).unwrap(), *v, "version {k}");
    }
}
