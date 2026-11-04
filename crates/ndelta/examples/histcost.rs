//! One file's version chain stored as deltas: each version after the one before ("after"),
//! after the last 16 given whole to `encode` ("history"), or pushed into a `Chain` ("chain").
//! Prints the deltas' bytes; run under `perf stat` for the encoder's cost.
//! Usage: histcost <level> <after|history|chain> <threads> <dir with v0..vN> [verify]

#![allow(clippy::print_stdout, clippy::unwrap_used)]

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let level: u8 = args[0].parse().unwrap();
    let mode = args[1].as_str();
    let threads: usize = args[2].parse().unwrap();
    let dir = std::path::Path::new(&args[3]);
    let verify = args.get(4).is_some();
    let mut versions = Vec::new();
    while let Ok(v) = std::fs::read(dir.join(format!("v{}", versions.len()))) {
        versions.push(v);
    }
    let options = ndelta::Options::level(level).threads(threads);
    let mut total = 0usize;
    let mut sum = 0u64;
    let mut chain = ndelta::Chain::new(options);
    if mode == "chain" {
        chain.push(&versions[0]);
    }
    for k in 1..versions.len() {
        let new = &versions[k];
        let delta = match mode {
            "after" => ndelta::encode_with(&versions[k - 1][..], new, options),
            "history" => {
                let history: Vec<ndelta::Version> = versions[k.saturating_sub(16)..k].iter().map(|v| ndelta::Version::Data(v)).collect();
                ndelta::encode_with(&history[..], new, options).unwrap()
            }
            _ => chain.push(new),
        };
        if verify {
            let history: Vec<ndelta::Version> = versions[..k].iter().map(|v| ndelta::Version::Data(v)).collect();
            assert_eq!(&ndelta::decode(&history[..], &delta).unwrap(), new);
        }
        total += delta.len();
        sum = delta.iter().fold(sum, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
    }
    println!("{total} {sum:016x}");
}
