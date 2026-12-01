//! Research tool (`knobs`): `piecetime LIST [ROUNDS]`: LIST has lines `BASE DELTA [NEW]`; each
//! delta decoded in this process on one thread, `ROUNDS` times (3), the output checked against
//! NEW; per delta the least whole decode time and each container piece's least time over the
//! rounds (`PIECE kind plain these ns`). Run with
//! `GLIBC_TUNABLES=glibc.malloc.mmap_threshold=65536` for fresh buffers as decloop.
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stdout)]

#[cfg(ndelta_knobs)]
use std::time::Instant;

#[cfg(ndelta_knobs)]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let rounds: usize = args.get(2).and_then(|r| r.parse().ok()).unwrap_or(3);
    for line in std::fs::read_to_string(&args[1]).unwrap().lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 2 {
            continue;
        }
        let base = std::fs::read(f[0]).unwrap();
        let delta = std::fs::read(f[1]).unwrap();
        let new = f.get(2).map(|n| std::fs::read(n).unwrap());
        let mut best = u128::MAX;
        let mut pieces: Vec<(String, u128)> = Vec::new();
        for r in 0..rounds {
            let _ = ndelta::research_pieces();
            let s = Instant::now();
            let out = ndelta::decode_with(&base, &delta, ndelta::DecodeOptions::default().threads(1)).unwrap();
            best = best.min(s.elapsed().as_nanos());
            if r == 0 && new.as_ref().is_some_and(|n| *n != out) {
                println!("MISMATCH {}", f[1]);
            }
            drop(out);
            let these = ndelta::research_pieces();
            for (k, p) in these.iter().enumerate() {
                let (head, ns) = p.rsplit_once(' ').unwrap();
                let ns: u128 = ns.parse().unwrap();
                if r == 0 {
                    pieces.push((head.to_string(), ns));
                } else if let Some(q) = pieces.get_mut(k) {
                    q.1 = q.1.min(ns);
                }
            }
        }
        println!("DECODE {} {best} {}", f[1], pieces.len());
        for (head, ns) in pieces {
            println!("PIECE {head} {ns}");
        }
    }
}

/// Without the research build: says how to make one.
#[cfg(not(ndelta_knobs))]
fn main() {
    eprintln!("piecetime needs a research build: RUSTFLAGS=\"--cfg ndelta_knobs\"");
}
