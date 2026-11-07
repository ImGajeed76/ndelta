//! Many small encodes in one process, as a repacker or backup makes them: every pair of a list
//! (or every version of each history after the versions before it) encoded in turn, `ROUNDS`
//! times, by the plain functions or by one reused `Encoder`; allocations counted over the
//! encodes, and the most bytes held at once (inputs included; with `PEAKAT`, what was held then,
//! as in decloop). `check` encodes each both ways and compares the deltas. Env `FREED`: one 8 MB
//! buffer dropped first; `THREADS`: threads of the encodes (1).
//!
//! Usage: encloop pairs <list: lines "base<TAB>delta<TAB>new"> <level> <mode>
//!        encloop history <list: lines "dir n", versions dir/v0..> <level> <mode>
//!        encloop many <list as history> <level> <mode>: every later version after v0 (one base,
//!        many new versions; env `MANY`: only the first that many)
//! with <mode> plain|reuse|check|load, or for pairs mut (`encode_with_mut`, as the CLI)

#![allow(clippy::print_stdout, clippy::unwrap_used, clippy::cast_precision_loss)]

#[path = "common/alloc.rs"]
mod alloc;

/// One encode: the plain function's delta (`None`) or the encoder's into the buffer given.
type Code<'a> = dyn Fn(&mut ndelta::Encoder, Option<&mut Vec<u8>>) -> Vec<u8> + 'a;

fn main() {
    alloc::peak_at_from_env();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let list = std::fs::read_to_string(&args[1]).unwrap();
    let options = ndelta::Options::level(args[2].parse().unwrap()).threads(std::env::var("THREADS").map_or(1, |t| t.parse().unwrap()));
    let mode = args[3].as_str();
    let rounds: usize = std::env::var("ROUNDS").map_or(1, |r| r.parse().unwrap());
    if args[0] == "pairs" && mode == "mut" {
        return pairs_mut(&list, options, rounds);
    }
    let mut encoder = ndelta::Encoder::new();

    let mut out = Vec::new();
    let (mut n, mut bytes, mut coded) = (0usize, 0usize, 0usize);
    // FNV-1a over the deltas, to compare binaries.
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    // `code(encoder, None)` is the plain function's delta, `code(encoder, Some(out))` the
    // encoder's into `out`.
    let mut one = |code: &Code, encoder: &mut ndelta::Encoder, new: &[u8]| {
        match mode {
            "plain" => out = code(encoder, None),
            "reuse" => {
                code(encoder, Some(&mut out));
            }
            "check" => {
                let plain = code(encoder, None);
                code(encoder, Some(&mut out));
                assert!(plain == out, "deltas differ");
            }
            _ => return,
        }
        for &b in &out {
            hash = (hash ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
        }
        coded += out.len();
        n += 1;
        bytes += new.len();
    };
    if args[0] == "pairs" {
        let cases: Vec<[Vec<u8>; 2]> = list
            .lines()
            .map(|l| {
                let p: Vec<&str> = l.split('\t').collect();
                [std::fs::read(p[0]).unwrap(), std::fs::read(p[2]).unwrap()]
            })
            .collect();
        let counts = start();
        for _ in 0..rounds {
            for [base, new] in &cases {
                let call = |encoder: &mut ndelta::Encoder, into: Option<&mut Vec<u8>>| match into {
                    None => ndelta::encode_with(&base[..], new, options),
                    Some(into) => {
                        encoder.encode_into(&base[..], new, options, into).unwrap();
                        Vec::new()
                    }
                };
                one(&call, &mut encoder, new);
            }
        }
        report(n, bytes, counts);
        println!("deltas hash {hash:016x}, {coded} B");
    } else if args[0] == "many" {
        let chains = read_chains(&list);
        let targets: usize = std::env::var("MANY").map_or(usize::MAX, |t| t.parse().unwrap());
        let counts = start();
        for _ in 0..rounds {
            for versions in &chains {
                let base = &versions[0];
                for new in versions[1..].iter().take(targets) {
                    let call = |encoder: &mut ndelta::Encoder, into: Option<&mut Vec<u8>>| match into {
                        None => ndelta::encode_with(&base[..], new, options),
                        Some(into) => {
                            encoder.encode_into(&base[..], new, options, into).unwrap();
                            Vec::new()
                        }
                    };
                    one(&call, &mut encoder, new);
                }
            }
        }
        report(n, bytes, counts);
        println!("deltas hash {hash:016x}, {coded} B");
    } else {
        let chains = read_chains(&list);
        let counts = start();
        for _ in 0..rounds {
            for versions in &chains {
                for k in 1..versions.len() {
                    let history: Vec<ndelta::Version> = versions[..k].iter().map(|v| ndelta::Version::Data(v)).collect();
                    let new = &versions[k];
                    let call = |encoder: &mut ndelta::Encoder, into: Option<&mut Vec<u8>>| match into {
                        None => ndelta::encode_with(&history[..], new, options).unwrap(),
                        Some(into) => {
                            encoder.encode_into(&history[..], new, options, into).unwrap();
                            Vec::new()
                        }
                    };
                    one(&call, &mut encoder, new);
                }
            }
        }
        report(n, bytes, counts);
        println!("deltas hash {hash:016x}, {coded} B");
    }
}

/// `pairs` in mode `mut`: as the CLI encodes, by `encode_with_mut` (inputs filtered in place).
fn pairs_mut(list: &str, options: ndelta::Options, rounds: usize) {
    let mut cases: Vec<[Vec<u8>; 2]> = list
        .lines()
        .map(|l| {
            let p: Vec<&str> = l.split('\t').collect();
            [std::fs::read(p[0]).unwrap(), std::fs::read(p[2]).unwrap()]
        })
        .collect();
    let (mut n, mut bytes, mut coded) = (0usize, 0usize, 0usize);
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let counts = start();
    for _ in 0..rounds {
        for [base, new] in &mut cases {
            let delta = ndelta::encode_with_mut(base, new, options);
            for &b in &delta {
                hash = (hash ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
            }
            coded += delta.len();
            n += 1;
            bytes += new.len();
        }
    }
    report(n, bytes, counts);
    println!("deltas hash {hash:016x}, {coded} B");
}

/// The versions of each history of a list (lines "dir n", versions dir/v0..).
fn read_chains(list: &str) -> Vec<Vec<Vec<u8>>> {
    list.lines()
        .map(|l| {
            let (dir, count) = l.rsplit_once(' ').unwrap();
            let count: usize = count.trim().parse().unwrap();
            (0..count).map(|k| std::fs::read(format!("{dir}/v{k}")).unwrap()).collect()
        })
        .collect()
}

fn start() -> (usize, usize) {
    // `FREED`: as a program that has read and dropped a large file (glibc then serves blocks
    // up to that size from its heap instead of mapping each afresh).
    if std::env::var_os("FREED").is_some() {
        drop(std::hint::black_box(vec![1u8; 8 << 20]));
    }
    alloc::start()
}

fn report(n: usize, bytes: usize, counts: (usize, usize)) {
    let (a, b, peak, now) = alloc::stop(counts);
    println!(
        "{n} encodes, {bytes} B in; {a} allocations ({:.1} per encode), {b} B allocated ({:.0} per encode), at most {peak} B held, {now} B still held",
        a as f64 / n.max(1) as f64,
        b as f64 / n.max(1) as f64
    );
    alloc::print_peak(&["ndelta", "encloop"]);
}
