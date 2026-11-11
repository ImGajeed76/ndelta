//! Reading a real history: `Chain::read` of every version (decode time per version per MB) against a
//! plain copy of each version. Usage: readbench <dir of histories> [level]

#![allow(clippy::print_stdout, clippy::unwrap_used, clippy::cast_precision_loss)]

use std::time::Instant;

fn main() {
    let mut args = std::env::args().skip(1);
    let root = args.next().unwrap();
    let level: u8 = args.next().map_or(3, |a| a.parse().unwrap());
    let options = ndelta::Options::level(level);
    let mut dirs: Vec<_> = std::fs::read_dir(&root).unwrap().map(|e| e.unwrap().path()).collect();
    dirs.sort();
    for dir in dirs {
        let mut versions = Vec::new();
        while let Ok(v) = std::fs::read(dir.join(format!("v{}", versions.len()))) {
            versions.push(v);
        }
        let mut chain = ndelta::Chain::new(options);
        let deltas: Vec<Vec<u8>> = versions.iter().map(|v| chain.push(v)).collect();
        let bytes: usize = versions.iter().map(Vec::len).sum();
        let mut best = f64::MAX;
        for _ in 0..std::env::var("REPS").map_or(3, |r| r.parse().unwrap()) {
            let t = Instant::now();
            let mut reader = ndelta::Chain::new(options);
            for d in &deltas {
                std::hint::black_box(reader.read(d, ndelta::DecodeOptions::default()).unwrap());
            }
            best = best.min(t.elapsed().as_secs_f64());
        }
        let t = Instant::now();
        for v in &versions {
            std::hint::black_box(v.clone());
        }
        let copy = t.elapsed().as_secs_f64();
        let ops: usize = deltas.iter().map(Vec::len).sum();
        println!(
            "{} n={} {:.0} KB avg, deltas {ops} B: read {:.1} ms = {:.0} us/MB-version, copy {:.0} us/MB",
            dir.file_name().unwrap().to_string_lossy(),
            versions.len(),
            bytes as f64 / versions.len() as f64 / 1e3,
            best * 1e3,
            best * 1e6 / (bytes as f64 / 1e6),
            copy * 1e6 / (bytes as f64 / 1e6)
        );
    }
}
