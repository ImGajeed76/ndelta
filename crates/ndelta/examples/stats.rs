//! Research statistics: where the bits go.

#![allow(clippy::print_stdout, clippy::unwrap_used, clippy::cast_precision_loss)]

#[cfg(ndelta_research)]
fn main() {
    let mut total = [0u64; 32];
    let mut bytes = 0;
    let mut approx = [(0.0, 0); 4];
    ndelta::approx_stats::enable();
    for path in std::env::args().skip(1) {
        let base = std::fs::read(format!("{path}.base")).unwrap();
        let new = std::fs::read(format!("{path}.new")).unwrap();
        // LEVEL picks the level (default: the default level).
        bytes += match std::env::var("LEVEL").ok().and_then(|l| l.parse().ok()) {
            Some(level) => ndelta::encode_with(&base, &new, ndelta::Options::level(level)).len(),
            None => ndelta::encode(&base, &new).len(),
        };
        for (t, s) in total.iter_mut().zip(ndelta::stats::take()) {
            *t += s;
        }
        for (t, s) in approx.iter_mut().zip(ndelta::approx_stats::take()) {
            t.0 += s.0;
            t.1 += s.1;
        }
    }
    if let Ok(path) = std::env::var("DUMP_OPS") {
        std::fs::write(path, ndelta::stats::take_ops()).unwrap();
    }
    if let Ok(path) = std::env::var("DUMP_OPLOG") {
        use std::fmt::Write;
        let mut out = String::new();
        for (at, len, bits) in ndelta::stats::take_op_log() {
            writeln!(out, "{at} {len} {bits:.3}").unwrap();
        }
        std::fs::write(path, out).unwrap();
    }
    if let Ok(path) = std::env::var("DUMP_LITERALS") {
        std::fs::write(path, ndelta::stats::take_literals()).unwrap();
    }
    let kb = |b: u64| b as f64 / 8.0 / 1024.0;
    println!(
        "delta bytes {bytes}  dp positions {} candidates {} blocks {}",
        total[20], total[21], total[22]
    );
    println!(
        "literals: {:.1} KiB over {} bytes = {:.2} bits/byte (flag {:.2} bits/byte, {} after a copy)",
        kb(total[0]),
        total[1],
        total[0] as f64 / total[1] as f64,
        total[2] as f64 / total[1] as f64,
        total[3]
    );
    for (k, name) in ["rep0", "rep", "base", "target"].iter().enumerate() {
        let i = (k + 1) * 3 + 2;
        println!(
            "{name:>6}: n={:>6} flags {:.1} KiB dist {:.1} KiB len {:.1} KiB",
            total[25 + k],
            kb(total[i]),
            kb(total[i + 1]),
            kb(total[i + 2])
        );
    }
    println!(
        "approx: unchanged flags {:.1} KiB / {}, changed flags {:.1} KiB / {}, diff bits {:.1} KiB, word bits {:.1} KiB / {} fields",
        approx[0].0 / 1024.0,
        approx[0].1,
        approx[1].0 / 1024.0,
        approx[1].1,
        approx[2].0 / 1024.0,
        approx[3].0 / 1024.0,
        approx[3].1
    );
}

/// Without the research build: says how to make one.
#[cfg(not(ndelta_research))]
fn main() {
    eprintln!("stats needs a research build: RUSTFLAGS=\"--cfg ndelta_knobs --cfg ndelta_research\"");
}
