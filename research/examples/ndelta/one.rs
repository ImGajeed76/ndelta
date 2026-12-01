//! Encodes and decodes one pair, printing sizes and times.

#![allow(clippy::print_stdout, clippy::unwrap_used)]

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let base = std::fs::read(&args[1]).unwrap();
    let new = std::fs::read(&args[2]).unwrap();
    let t = std::time::Instant::now();
    let delta = ndelta::encode(&base, &new);
    let e = t.elapsed();
    let t = std::time::Instant::now();
    let back = ndelta::decode(&base, &delta).unwrap();
    let d = t.elapsed();
    assert!(back == new, "roundtrip failed");
    println!(
        "base {} new {} delta {} enc {e:?} dec {d:?}",
        base.len(),
        new.len(),
        delta.len()
    );
}
