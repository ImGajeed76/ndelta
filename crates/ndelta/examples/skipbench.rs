//! Skip deltas: storage bytes and read depth when version k is encoded against version
//! k - b^v (v = the number of trailing zero digits of k in base b) instead of k - 1.
//! Usage: skipbench <dir of histories, each a dir of v0, v1, ...> [level]

#![allow(clippy::print_stdout, clippy::unwrap_used, clippy::cast_precision_loss)]

fn skip_base(k: usize, b: usize) -> usize {
    let mut step = 1;
    while k.is_multiple_of(step * b) {
        step *= b;
    }
    k - step
}

fn main() {
    let mut args = std::env::args().skip(1);
    let root = args.next().unwrap();
    let level: u8 = args.next().map_or(3, |a| a.parse().unwrap());
    let options = ndelta::Options::level(level);
    let schemes = [2usize, 4, 8, 16, 32];
    let mut dirs: Vec<_> = std::fs::read_dir(&root).unwrap().map(|e| e.unwrap().path()).collect();
    dirs.sort();
    for dir in dirs {
        let mut versions = Vec::new();
        while let Ok(v) = std::fs::read(dir.join(format!("v{}", versions.len()))) {
            versions.push(v);
        }
        let n = versions.len();
        let size = |base: usize, k: usize| ndelta::encode_with(&versions[base][..], &versions[k], options).len();
        let chain: usize = (1..n).map(|k| size(k - 1, k)).sum();
        let mut pushed = ndelta::Chain::new(options);
        let _ = pushed.push(&versions[0]);
        let history: usize = (1..n).map(|k| pushed.push(&versions[k]).len()).sum();
        print!("{} n={n} chain {chain} history {:.3}", dir.file_name().unwrap().to_string_lossy(), history as f64 / chain as f64);
        for &b in &schemes {
            let mut depth = vec![0usize; n];
            let mut bytes = 0;
            for k in 1..n {
                let j = skip_base(k, b);
                depth[k] = depth[j] + 1;
                bytes += size(j, k);
            }
            let mean = depth.iter().sum::<usize>() as f64 / n as f64;
            print!(" | b{b} {:.3} depth {mean:.1}/{}", bytes as f64 / chain as f64, depth.iter().max().unwrap());
        }
        println!();
    }
}
