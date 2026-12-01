//! Encodes one pair repeatedly, for profiling.

#![allow(clippy::print_stdout, clippy::unwrap_used)]

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let base = std::fs::read(&args[1]).unwrap();
    let new = std::fs::read(&args[2]).unwrap();
    let n: usize = args[3].parse().unwrap();
    let t = std::time::Instant::now();
    let mut size = 0;
    for _ in 0..n {
        size = std::hint::black_box(ndelta::encode(&base, &new)).len();
    }
    println!(
        "delta {size} enc {:?}/iter",
        t.elapsed() / u32::try_from(n).unwrap()
    );
}
