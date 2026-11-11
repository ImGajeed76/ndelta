//! Building a store version by version: `encode` after the history given as deltas (rebuilt each
//! time) against `Chain::push`. Usage: chainbench [versions] [KiB]

#![allow(clippy::print_stdout, clippy::unwrap_used, clippy::cast_possible_truncation)]

use std::time::Instant;

fn main() {
    let mut args = std::env::args().skip(1);
    let n: usize = args.next().map_or(100, |a| a.parse().unwrap());
    let kib: usize = args.next().map_or(1024, |a| a.parse().unwrap());
    let mut state = 7u64;
    let mut rand = move || {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        state >> 33
    };
    let mut v: Vec<u8> = (0..kib * 1024).map(|_| b"abcdefgh ijklmno\n"[(rand() % 17) as usize]).collect();
    let mut versions = Vec::new();
    for _ in 0..n {
        for _ in 0..3 {
            let at = (rand() as usize) % (v.len() - 64);
            v.splice(at..at + 20, b"an edited line of text\n".iter().copied());
        }
        versions.push(v.clone());
    }
    let options = ndelta::Options::default();
    let t = Instant::now();
    let mut deltas: Vec<Vec<u8>> = Vec::new();
    for version in &versions {
        let history: Vec<ndelta::Version> = deltas.iter().map(|d| ndelta::Version::Delta(d)).collect();
        deltas.push(ndelta::encode(&history, version).unwrap());
    }
    let whole = t.elapsed();
    let t = Instant::now();
    let mut chain = ndelta::Chain::new(options);
    let pushed: Vec<Vec<u8>> = versions.iter().map(|v| chain.push(v)).collect();
    let chained = t.elapsed();
    assert_eq!(pushed, deltas);
    let t = Instant::now();
    let mut reader = ndelta::Chain::new(options);
    for (d, v) in pushed.iter().zip(&versions) {
        assert_eq!(reader.read(d, ndelta::DecodeOptions::default()).unwrap(), *v);
    }
    println!(
        "{n} versions of {kib} KiB: encode after the history as deltas {:.2?}, Chain::push {:.2?}; Chain::read all {:.2?}; deltas {} B",
        whole,
        chained,
        t.elapsed(),
        pushed.iter().map(Vec::len).sum::<usize>()
    );
}
