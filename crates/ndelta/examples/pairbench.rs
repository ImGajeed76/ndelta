//! In-process encode and decode time of consecutive versions (one thread), by new size.
//! Usage: pairbench <dir of histories, each a dir of v0, v1, ...> [level] [max bytes]

#![allow(clippy::print_stdout, clippy::unwrap_used, clippy::cast_precision_loss)]

use std::time::Instant;

fn main() {
    let mut args = std::env::args().skip(1);
    let root = args.next().unwrap();
    let level: u8 = args.next().map_or(3, |a| a.parse().unwrap());
    let max: usize = args.next().map_or(usize::MAX, |a| a.parse().unwrap());
    let options = ndelta::Options::level(level).threads(1);
    let mut pairs = Vec::new();
    for dir in std::fs::read_dir(&root).unwrap() {
        let dir = dir.unwrap().path();
        let mut prev: Option<Vec<u8>> = None;
        let mut k = 0;
        while let Ok(v) = std::fs::read(dir.join(format!("v{k}"))) {
            if let Some(p) = prev.take().filter(|_| v.len() <= max) {
                pairs.push((p, v.clone()));
            }
            prev = Some(v);
            k += 1;
        }
    }
    let reps = std::env::var("REPS").map_or(3, |r| r.parse().unwrap());
    let mut buckets = [(0usize, 0f64, 0f64, 0usize); 6];
    for (base, new) in &pairs {
        let (mut te, mut td) = (f64::MAX, f64::MAX);
        let mut delta = Vec::new();
        for _ in 0..reps {
            let t = Instant::now();
            delta = ndelta::encode_with(&base[..], new, options);
            te = te.min(t.elapsed().as_secs_f64());
            let t = Instant::now();
            std::hint::black_box(ndelta::decode(&base[..], &delta).unwrap());
            td = td.min(t.elapsed().as_secs_f64());
        }
        let b = match new.len() {
            0..1024 => 0,
            1024..4096 => 1,
            4096..16384 => 2,
            16384..65536 => 3,
            65536..262_144 => 4,
            _ => 5,
        };
        buckets[b].0 += 1;
        buckets[b].1 += te;
        buckets[b].2 += td;
        buckets[b].3 += delta.len();
    }
    for (b, (n, te, td, bytes)) in buckets.iter().enumerate() {
        if *n > 0 {
            println!(
                "<{:>4} KiB: {n:>5} pairs, encode {:>7.1} us, decode {:>6.1} us per pair, delta {:.0} B",
                [1, 4, 16, 64, 256, 99999][b],
                te / *n as f64 * 1e6,
                td / *n as f64 * 1e6,
                *bytes as f64 / *n as f64
            );
        }
    }
}
