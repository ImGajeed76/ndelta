#![allow(clippy::print_stdout, clippy::unwrap_used)]

fn main() {
    let list = std::fs::read_to_string(std::env::args().nth(1).unwrap()).unwrap();
    let pairs: Vec<(Vec<u8>, Vec<u8>)> = list
        .lines()
        .map(|p| (std::fs::read(format!("{p}.base")).unwrap(), std::fs::read(format!("{p}.new")).unwrap()))
        .collect();
    let rounds: u32 = std::env::var("ROUNDS").ok().map_or(1, |r| r.parse().unwrap());
    let t = std::time::Instant::now();
    let mut total = 0;
    for _ in 0..rounds {
        total = 0;
        for (base, new) in &pairs {
            total += ndelta::encode(base, new).len();
        }
    }
    let enc = t.elapsed() / rounds;
    for (base, new) in &pairs {
        let delta = ndelta::encode(base, new);
        assert!(ndelta::decode(base, &delta).unwrap() == *new, "roundtrip failed");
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
    let bytes: usize = pairs.iter().map(|p| p.1.len()).sum();
    println!("delta {total} enc {enc:?} ({:.0} MB/s)", bytes as f64 / enc.as_secs_f64() / 1e6);
}
