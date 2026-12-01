//! Research tool for exact deflate speed. `zcorpus dump DIR FILE...` writes every stream of
//! the FILEs that zlib's settings rebuild ([`find_recipe`]) to DIR as `<file>-<k>.z` (recipe
//! length, recipe, plain length, plain, stream); `zcorpus bench REPS FILE.z...` rebuilds each
//! REPS times, checks the bytes and prints the best time per stream.
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stdout, clippy::cast_precision_loss, clippy::cast_possible_truncation)]

#[path = "shared/streams.rs"]
mod streams;

use ndelta_deflate::zlib::{Recipe, deflate_recipe, find_recipe};
use std::time::Instant;

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    match a[0].as_str() {
        "dump" => {
            for (f, path) in a[2..].iter().enumerate() {
                let data = std::fs::read(path).unwrap();
                let (mut exact, mut other) = (0, 0);
                for (k, s) in streams::streams(&data).into_iter().enumerate() {
                    let t = ndelta_deflate::inflate::inflate_tokens(&s.raw, streams::LIMIT).unwrap();
                    let Some(r) = find_recipe(&t, &s.raw) else {
                        other += 1;
                        continue;
                    };
                    exact += 1;
                    let rec = r.to_bytes();
                    let mut out = Vec::new();
                    out.extend_from_slice(&(rec.len() as u32).to_le_bytes());
                    out.extend_from_slice(&rec);
                    out.extend_from_slice(&(t.plain.len() as u64).to_le_bytes());
                    out.extend_from_slice(&t.plain);
                    out.extend_from_slice(&s.raw);
                    std::fs::write(format!("{}/{f}-{k}.{}.z", a[1], s.kind), out).unwrap();
                }
                println!("{path}: {exact} exact, {other} other");
            }
        }
        "bench" => {
            let reps: usize = a[1].parse().unwrap();
            for path in &a[2..] {
                let d = std::fs::read(path).unwrap();
                let rl = u32::from_le_bytes(d[..4].try_into().unwrap()) as usize;
                let recipe = Recipe::from_bytes(&d[4..4 + rl]).unwrap();
                let pl = u64::from_le_bytes(d[4 + rl..12 + rl].try_into().unwrap()) as usize;
                let (plain, stream) = d[12 + rl..].split_at(pl);
                let mut best = f64::MAX;
                for _ in 0..reps {
                    let t = Instant::now();
                    let out = deflate_recipe(plain, recipe);
                    best = best.min(t.elapsed().as_secs_f64());
                    assert!(out == stream, "{path}: rebuilt bytes differ");
                }
                println!("{path} {} {} {:.6}", plain.len(), recipe.settings.level, best);
            }
        }
        _ => panic!("zcorpus dump DIR FILE... | zcorpus bench REPS FILE.z..."),
    }
}
