//! A version store's encodes, version by version: every version of each history (list lines `dir n`,
//! versions `dir/v0..`) encoded after the ones before it (the first after none, as a store keeps it),
//! by one `Chain` per history (`chain`) or by the plain function given the history (`plain`, as
//! `encode_with` without state). Prints how many, the bytes coded and an FNV-1a hash of the deltas
//! (equal hashes: equal deltas), to compare the two and builds under `perf stat`.
//!
//! Usage: chainstep <list> <level> chain|plain

#![allow(clippy::print_stdout, clippy::unwrap_used)]

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let options = ndelta::Options::level(args[1].parse().unwrap()).threads(1);
    let chain = match args[2].as_str() {
        "chain" => true,
        "plain" => false,
        m => panic!("mode {m}: chain or plain"),
    };
    let (mut hash, mut coded, mut n) = (0xcbf2_9ce4_8422_2325u64, 0usize, 0usize);
    for line in std::fs::read_to_string(&args[0]).unwrap().lines() {
        let (dir, count) = line.rsplit_once(' ').unwrap();
        let versions: Vec<Vec<u8>> = (0..count.trim().parse::<usize>().unwrap()).map(|k| std::fs::read(format!("{dir}/v{k}")).unwrap()).collect();
        let mut writer = ndelta::Chain::new(options);
        for (k, v) in versions.iter().enumerate() {
            let delta = if chain {
                writer.push(v)
            } else {
                let history: Vec<ndelta::Version> = versions[..k].iter().map(|v| ndelta::Version::Data(v)).collect();
                ndelta::encode_with(&history[..], v, options).unwrap()
            };
            for &b in &delta {
                hash = (hash ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
            }
            coded += delta.len();
            n += 1;
        }
    }
    println!("{n} encodes, {coded} B, deltas hash {hash:016x}");
}
