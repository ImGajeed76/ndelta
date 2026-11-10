//! Decode speed against libzstd, in process: `zstdbench FILE.zst [rounds]`.

#![allow(clippy::print_stdout, clippy::cast_precision_loss)]

use std::time::Instant;

fn main() {
    let path = std::env::args().nth(1).expect("usage: zstdbench FILE.zst [rounds]");
    let rounds: u32 = std::env::args().nth(2).and_then(|r| r.parse().ok()).unwrap_or(20);
    let data = std::fs::read(&path).expect("read");
    let reference = zstd::stream::decode_all(&data[..]).expect("libzstd");
    let (mut ours, mut theirs) = (f64::MAX, f64::MAX);
    for _ in 0..rounds {
        let t = Instant::now();
        let out = ndelta_zstd::decode(&data, usize::try_from(1u64 << 34).unwrap_or(usize::MAX)).expect("ours");
        ours = ours.min(t.elapsed().as_secs_f64());
        assert!(out.as_slice() == reference.as_slice(), "outputs differ");
        let t = Instant::now();
        let out = zstd::stream::decode_all(&data[..]).expect("libzstd");
        theirs = theirs.min(t.elapsed().as_secs_f64());
        assert_eq!(out.len(), reference.len());
    }
    let mb = reference.len() as f64 / 1e6;
    println!("{path}: {mb:.1} MB, ours {:.1} ms ({:.0} MB/s), libzstd {:.1} ms ({:.0} MB/s), {:.2}x", ours * 1e3, mb / ours, theirs * 1e3, mb / theirs, ours / theirs);
}
