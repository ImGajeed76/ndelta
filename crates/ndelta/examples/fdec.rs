//! Times one delta's decode: the first (building the static tables it needs) and the best of
//! N more (tables built). Usage: fdec BASE DELTA [N]

#![allow(clippy::print_stdout, clippy::unwrap_used)]

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let base = std::fs::read(&args[1]).unwrap();
    let delta = std::fs::read(&args[2]).unwrap();
    let n: usize = args.get(3).map_or(30, |a| a.parse().unwrap());
    let t = std::time::Instant::now();
    let len = std::hint::black_box(ndelta::decode(&base, &delta).unwrap()).len();
    let first = t.elapsed();
    let mut best = std::time::Duration::MAX;
    for _ in 0..n {
        let t = std::time::Instant::now();
        std::hint::black_box(ndelta::decode(&base, &delta).unwrap());
        best = best.min(t.elapsed());
    }
    println!("{len} first {} best {}", first.as_nanos(), best.as_nanos());
}
