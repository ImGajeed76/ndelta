//! Encodes and decodes a list of pairs, printing totals.

#![allow(clippy::print_stdout, clippy::unwrap_used, clippy::cast_precision_loss)]

fn main() {
    let list = std::fs::read_to_string(std::env::args().nth(1).unwrap()).unwrap();
    let pairs: Vec<(Vec<u8>, Vec<u8>)> = list
        .lines()
        .map(|p| {
            (
                std::fs::read(format!("{p}.base")).unwrap(),
                std::fs::read(format!("{p}.new")).unwrap(),
            )
        })
        .collect();
    let rounds: u32 = std::env::var("ROUNDS")
        .ok()
        .map_or(1, |r| r.parse().unwrap());
    let enc_rounds = if std::env::var_os("DEC_ONLY").is_some() {
        1
    } else {
        rounds
    };
    let t = std::time::Instant::now();
    let mut total = 0;
    for _ in 0..enc_rounds {
        total = 0;
        for (base, new) in &pairs {
            total += ndelta::encode(base, new).len();
        }
    }
    let enc = t.elapsed() / enc_rounds;
    let deltas: Vec<Vec<u8>> = pairs.iter().map(|(b, n)| ndelta::encode(b, n)).collect();
    let t = std::time::Instant::now();
    for _ in 0..rounds {
        for ((base, _), delta) in pairs.iter().zip(&deltas) {
            std::hint::black_box(ndelta::decode(base, delta).unwrap());
        }
    }
    let dec = t.elapsed() / rounds;
    for ((base, new), delta) in pairs.iter().zip(&deltas) {
        assert!(
            ndelta::decode(base, delta).unwrap() == *new,
            "roundtrip failed"
        );
    }
    if std::env::var_os("SLOWEST").is_some() {
        let mut times: Vec<(std::time::Duration, usize, usize, &str)> = pairs
            .iter()
            .zip(list.lines())
            .map(|((b, n), name)| {
                let t = std::time::Instant::now();
                let d = ndelta::encode(b, n).len();
                (t.elapsed(), n.len(), d, name)
            })
            .collect();
        times.sort();
        for (t, n, d, name) in times.iter().rev().take(12) {
            println!("{t:>12?} new {n:>8} delta {d:>7} {name}");
        }
    }
    if let Ok(path) = std::env::var("PERFILE") {
        let sizes: Vec<String> = deltas.iter().map(|d| d.len().to_string()).collect();
        std::fs::write(path, sizes.join("\n") + "\n").unwrap();
    }
    let bytes: usize = pairs.iter().map(|p| p.1.len()).sum();
    println!(
        "delta {total} enc {enc:?} ({:.0} MB/s) dec {dec:?} ({:.0} MB/s)",
        bytes as f64 / enc.as_secs_f64() / 1e6,
        bytes as f64 / dec.as_secs_f64() / 1e6
    );
}
