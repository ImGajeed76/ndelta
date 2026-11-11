//! Library calls on one thread, as a version store makes them (many small pairs in-process, no
//! process start-up): median encode and decode time per pair and MB/s by size of the new
//! version, per level. Every delta is checked to decode to the new version.
//!
//! Usage: libbench [options] <source>...
//! A source is `fair:<dir>` (`<dir>/corpus/<kind>/<case>/{0..4}`: pairs 3 -> 4 and 0 -> 4) or
//! `chains:<dir>` (`<dir>/<kind>/<name>/v0..vN`: consecutive versions; a suffix `%n`
//! keeps every n-th pair of each history), or `list:<file>` (the pairs a `--list` wrote).
//! Options: `--levels 0,1,3,5`; `--class <0-5>` only pairs of that size class; `--only <k>` only
//! the k-th of those (from 0: one process per pair for `perf stat`); `--budget <us>`
//! time per pair and step (default 2000; at least 3 calls, at most 1000); `--fixed <n>` exactly n
//! calls each (for `perf stat`: instructions per call); `--steps enc|dec|both|none` (`none`
//! only loads and checks, the baseline to subtract); `--list <file>` writes the pairs'
//! paths (base, tab, new) for other tools' harnesses; `--csv <file>` one line per pair and level;
//! `--threads <n>` encode and decode threads (default 1; 0 is the library's default, one per core).

#![allow(
    clippy::print_stdout,
    clippy::unwrap_used,
    clippy::cast_precision_loss,
    clippy::too_many_lines
)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

const CLASSES: [(&str, usize); 6] = [
    ("<4K", 4 << 10),
    ("<16K", 16 << 10),
    ("<64K", 64 << 10),
    ("<256K", 256 << 10),
    ("<1M", 1 << 20),
    (">=1M", usize::MAX),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Steps {
    Encode,
    Decode,
    Both,
    None,
}

struct Run {
    levels: Vec<u8>,
    class: Option<usize>,
    only: Option<usize>,
    budget: f64,
    fixed: Option<u32>,
    steps: Steps,
    threads: usize,
}

/// One pair at one level: new size, delta size and hash, best encode and decode seconds.
struct Row {
    level: u8,
    new: usize,
    delta: usize,
    hash: u64,
    enc: f64,
    dec: f64,
}

fn class_of(len: usize) -> usize {
    CLASSES.iter().position(|&(_, below)| len < below).unwrap()
}

/// The shortest time of `f` over calls until `budget` seconds have passed (at least 3, at most
/// 1000), or over exactly `fixed` calls; and the first call's result.
fn time<T>(run: &Run, mut f: impl FnMut() -> T) -> (f64, T) {
    let t = Instant::now();
    let first = f();
    let mut best = t.elapsed().as_secs_f64();
    let (mut calls, mut spent) = (1u32, best);
    loop {
        let done = match run.fixed {
            Some(n) => calls >= n,
            None => calls >= 1000 || (calls >= 3 && spent >= run.budget),
        };
        if done {
            return (best, first);
        }
        let t = Instant::now();
        std::hint::black_box(f());
        let s = t.elapsed().as_secs_f64();
        best = best.min(s);
        spent += s;
        calls += 1;
    }
}

fn bench(run: &Run, base: &[u8], new: &[u8], rows: &mut Vec<Row>) {
    for &level in &run.levels {
        let options = ndelta::Options::level(level).threads(run.threads);
        let decode = ndelta::DecodeOptions::default().threads(run.threads);
        let (enc, delta) = if matches!(run.steps, Steps::Encode | Steps::Both) {
            time(run, || ndelta::encode_with(base, new, options))
        } else {
            (0.0, ndelta::encode_with(base, new, options))
        };
        let (dec, back) = if matches!(run.steps, Steps::Decode | Steps::Both) {
            time(run, || ndelta::decode_with(base, &delta, decode).unwrap())
        } else {
            (0.0, ndelta::decode_with(base, &delta, decode).unwrap())
        };
        assert!(back == new, "round trip failed at level {level}");
        // FNV-1a, to compare builds' deltas byte for byte.
        let hash = delta.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
        rows.push(Row { level, new: new.len(), delta: delta.len(), hash, enc, dec });
    }
}

fn sorted_dirs(dir: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs
}

/// The pairs of a source as (base path, new path), in a fixed order.
fn pairs_of(source: &str) -> Vec<(PathBuf, PathBuf)> {
    let mut pairs = Vec::new();
    if let Some(root) = source.strip_prefix("fair:") {
        for kind in sorted_dirs(&Path::new(root).join("corpus")) {
            for case in sorted_dirs(&kind) {
                for from in ["3", "0"] {
                    if case.join(from).is_file() && case.join("4").is_file() {
                        pairs.push((case.join(from), case.join("4")));
                    }
                }
            }
        }
    } else if let Some(root) = source.strip_prefix("chains:") {
        let (root, every) = root.rsplit_once('%').map_or((root, 1), |(r, n)| (r, n.parse().unwrap()));
        for kind in sorted_dirs(Path::new(root)) {
            for history in sorted_dirs(&kind) {
                let mut k = 1;
                while history.join(format!("v{k}")).is_file() {
                    if (k - 1) % every == 0 {
                        pairs.push((history.join(format!("v{}", k - 1)), history.join(format!("v{k}"))));
                    }
                    k += 1;
                }
            }
        }
    } else if let Some(file) = source.strip_prefix("list:") {
        for line in std::fs::read_to_string(file).unwrap().lines() {
            let (base, new) = line.split_once('\t').unwrap();
            pairs.push((PathBuf::from(base), PathBuf::from(new)));
        }
    } else {
        panic!("source {source}: expected fair:<dir>, chains:<dir> or list:<file>");
    }
    pairs
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    match v.len() {
        0 => f64::NAN,
        n if n % 2 == 1 => v[n / 2],
        n => f64::midpoint(v[n / 2 - 1], v[n / 2]),
    }
}

fn main() {
    let mut run = Run { levels: vec![0, 1, 3, 5], class: None, only: None, budget: 2e-3, fixed: None, steps: Steps::Both, threads: 1 };
    let (mut list, mut csv, mut sources) = (None, None, Vec::new());
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().unwrap_or_else(|| panic!("{arg} needs a value"));
        match arg.as_str() {
            "--levels" => run.levels = value().split(',').map(|l| l.parse().unwrap()).collect(),
            "--class" => run.class = Some(value().parse().unwrap()),
            "--only" => run.only = Some(value().parse().unwrap()),
            "--budget" => run.budget = value().parse::<f64>().unwrap() * 1e-6,
            "--fixed" => run.fixed = Some(value().parse().unwrap()),
            "--steps" => {
                run.steps = match value().as_str() {
                    "enc" => Steps::Encode,
                    "dec" => Steps::Decode,
                    "both" => Steps::Both,
                    "none" => Steps::None,
                    s => panic!("--steps {s}"),
                }
            }
            "--list" => list = Some(value()),
            "--csv" => csv = Some(value()),
            "--threads" => run.threads = value().parse().unwrap(),
            _ => sources.push(arg),
        }
    }
    assert!(!sources.is_empty(), "usage: libbench [options] fair:<dir> | chains:<dir> | list:<file> ...");
    let pairs: Vec<(PathBuf, PathBuf)> = sources
        .iter()
        .flat_map(|s| pairs_of(s))
        .filter(|(_, new)| {
            run.class.is_none_or(|c| c == class_of(usize::try_from(new.metadata().unwrap().len()).unwrap()))
        })
        .enumerate()
        .filter(|&(k, _)| run.only.is_none_or(|only| only == k))
        .map(|(_, pair)| pair)
        .collect();
    let mut listed = String::new();
    let mut rows = Vec::new();
    let mut cached: Option<(PathBuf, Vec<u8>)> = None;
    for (base_path, new_path) in &pairs {
        // Consecutive versions: the last pair's new file is this pair's base.
        let base = match cached.take() {
            Some((p, data)) if p == *base_path => data,
            _ => std::fs::read(base_path).unwrap(),
        };
        let new = std::fs::read(new_path).unwrap();
        writeln!(listed, "{}\t{}", base_path.display(), new_path.display()).unwrap();
        bench(&run, &base, &new, &mut rows);
        cached = Some((new_path.clone(), new));
    }
    if let Some(list) = list {
        std::fs::write(list, listed).unwrap();
    }
    if let Some(csv) = csv {
        let mut out = String::from("level,new,delta,hash,enc_s,dec_s\n");
        for r in &rows {
            writeln!(out, "{},{},{},{:016x},{:.9},{:.9}", r.level, r.new, r.delta, r.hash, r.enc, r.dec).unwrap();
        }
        std::fs::write(csv, out).unwrap();
    }
    println!(
        "{} pairs; threads {}; per pair: median of the best time over calls; MB/s = new bytes / that time (median over pairs)",
        rows.len() / run.levels.len(),
        run.threads
    );
    println!("level class     pairs  new(med)  ratio   enc us   enc MB/s   dec us   dec MB/s");
    for &level in &run.levels {
        for (c, (name, _)) in CLASSES.iter().enumerate() {
            let class: Vec<&Row> = rows.iter().filter(|r| r.level == level && class_of(r.new) == c).collect();
            if class.is_empty() {
                continue;
            }
            let of = |f: fn(&Row) -> f64| median(class.iter().map(|r| f(r)).collect());
            println!(
                "{level:>5} {name:<7} {:>7} {:>9.0} {:>6.3} {:>8.1} {:>10.1} {:>8.1} {:>10.1}",
                class.len(),
                of(|r| r.new as f64),
                of(|r| r.delta as f64 / r.new.max(1) as f64),
                of(|r| r.enc * 1e6),
                of(|r| r.new as f64 / r.enc / 1e6),
                of(|r| r.dec * 1e6),
                of(|r| r.new as f64 / r.dec / 1e6),
            );
        }
    }
}
