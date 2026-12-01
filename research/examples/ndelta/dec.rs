//! Times decoding of a list of pairs.

#![allow(clippy::print_stdout, clippy::unwrap_used, clippy::cast_precision_loss)]

fn main() {
    let list = std::fs::read_to_string(std::env::args().nth(1).unwrap()).unwrap();
    let rounds: u32 = std::env::args().nth(2).map_or(20, |r| r.parse().unwrap());
    let cases: Vec<(Vec<u8>, Vec<u8>)> = list
        .lines()
        .map(|p| {
            let base = std::fs::read(format!("{p}.base")).unwrap();
            let new = std::fs::read(format!("{p}.new")).unwrap();
            let delta = ndelta::encode(&base, &new);
            (base, delta)
        })
        .collect();
    let bytes: usize = cases
        .iter()
        .map(|(b, d)| ndelta::decode(b, d).unwrap().len())
        .sum();
    let t = std::time::Instant::now();
    for _ in 0..rounds {
        for (base, delta) in &cases {
            std::hint::black_box(ndelta::decode(base, delta).unwrap());
        }
    }
    let dec = t.elapsed() / rounds.max(1);
    println!(
        "dec {dec:?} ({:.0} MB/s, {:.2} us/file)",
        bytes as f64 / dec.as_secs_f64() / 1e6,
        dec.as_secs_f64() * 1e6 / cases.len() as f64
    );
}
