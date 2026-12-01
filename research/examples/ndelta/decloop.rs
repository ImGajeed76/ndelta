//! Many small decodes in one process, as a version store reads them: every delta of a list
//! decoded in turn, `ROUNDS` times, by the plain functions or by one reused `Decoder`;
//! allocations counted over the decodes, and the most bytes held at once (inputs included), every
//! output checked. With `PEAKAT=<bytes>`, also what was held at the peak: every allocation of at
//! least that many bytes then live, with where it was made, and the bytes in smaller ones.
//!
//! Usage: decloop pairs <list: lines "base delta new"> plain|reuse|load
//!        decloop history <list: lines "dir n"> plain|reuse|load (dir/d0.. dir/d<n-1> written by
//!        `decloop chain <dir of v0..> <out dir> [level]`; each read rebuilds the last version)

#![allow(clippy::print_stdout, clippy::unwrap_used, clippy::cast_precision_loss)]

#[path = "common/alloc.rs"]
mod alloc;

fn main() {
    alloc::peak_at_from_env();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args[0] == "chain" {
        return chain(&args[1], &args[2], args.get(3).map_or(3, |l| l.parse().unwrap()));
    }
    let list = std::fs::read_to_string(&args[1]).unwrap();
    let mode = args[2].as_str();
    let rounds: usize = std::env::var("ROUNDS").map_or(1, |r| r.parse().unwrap());
    let mut decoder = ndelta::Decoder::new();
    let mut out = Vec::new();
    let (mut n, mut bytes) = (0usize, 0usize);
    if args[0] == "pairs" {
        let cases: Vec<[Vec<u8>; 3]> = list
            .lines()
            .map(|l| {
                let p: Vec<&str> = l.split('\t').collect();
                [std::fs::read(p[0]).unwrap(), std::fs::read(p[1]).unwrap(), std::fs::read(p[2]).unwrap()]
            })
            .collect();
        let counts = alloc::start();
        for _ in 0..rounds {
            for [base, delta, new] in &cases {
                match mode {
                    "plain" => out = ndelta::decode(&base[..], delta).unwrap(),
                    "reuse" => decoder.decode_into(&base[..], delta, ndelta::DecodeOptions::default(), &mut out).unwrap(),
                    _ => continue,
                }
                assert!(out == *new, "wrong output");
                n += 1;
                bytes += new.len();
            }
        }
        report(n, bytes, counts);
    } else {
        let chains: Vec<(Vec<Vec<u8>>, Vec<u8>)> = list
            .lines()
            .map(|l| {
                let (dir, count) = l.rsplit_once(' ').unwrap();
                let count: usize = count.trim().parse().unwrap();
                let deltas = (0..count).map(|k| std::fs::read(format!("{dir}/d{k}")).unwrap()).collect();
                (deltas, std::fs::read(format!("{dir}/last")).unwrap())
            })
            .collect();
        let counts = alloc::start();
        for _ in 0..rounds {
            for (deltas, last) in &chains {
                let (delta, before) = deltas.split_last().unwrap();
                let history: Vec<ndelta::Version> = before.iter().map(|d| ndelta::Version::Delta(d)).collect();
                match mode {
                    "plain" => out = ndelta::decode(&history[..], delta).unwrap(),
                    "reuse" => decoder.decode_into(&history[..], delta, ndelta::DecodeOptions::default(), &mut out).unwrap(),
                    _ => continue,
                }
                assert!(out == *last, "wrong output");
                n += deltas.len();
                bytes += last.len();
            }
        }
        report(n, bytes, counts);
    }
}

fn report(n: usize, bytes: usize, counts: (usize, usize)) {
    let (a, b, peak, now) = alloc::stop(counts);
    println!(
        "{n} decodes, {bytes} B out; {a} allocations ({:.1} per decode), {b} B allocated ({:.0} per decode), at most {peak} B held, {now} B still held",
        a as f64 / n.max(1) as f64,
        b as f64 / n.max(1) as f64,
    );
    alloc::print_peak(&["ndelta", "decloop"]);
}

/// Writes the deltas of the versions `v0..` in `dir` as `Chain::push` makes them to `out/d0..`,
/// and the last version to `out/last`; prints "out n".
fn chain(dir: &str, out: &str, level: u8) {
    let mut chain = ndelta::Chain::new(ndelta::Options::level(level));
    std::fs::create_dir_all(out).unwrap();
    let mut k = 0;
    let mut last = Vec::new();
    while let Ok(v) = std::fs::read(format!("{dir}/v{k}")) {
        std::fs::write(format!("{out}/d{k}"), chain.push(&v)).unwrap();
        last = v;
        k += 1;
    }
    std::fs::write(format!("{out}/last"), last).unwrap();
    println!("{out} {k}");
}
