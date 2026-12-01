//! Research: the word layer against the plain delta per pair. Reads `kind base new` lines from
//! stdin; LEVEL picks the level. Prints kind, path, plain size, layer size, encode µs of both, decode
//! check, then the cheap features.

#![allow(clippy::print_stdout, clippy::unwrap_used)]

#[cfg(ndelta_research)]
use std::io::BufRead;

#[cfg(ndelta_research)]
fn main() {
    let level = std::env::var("LEVEL").ok().and_then(|l| l.parse().ok()).unwrap_or(5);
    let options = ndelta::Options::level(level).words(false);
    let only_features = std::env::var("FEATURES_ONLY").is_ok();
    for (n, line) in std::io::stdin().lock().lines().enumerate() {
        let line = line.unwrap();
        let f: Vec<&str> = line.split('\t').collect();
        let base = std::fs::read(f[1]).unwrap();
        let new = std::fs::read(f[2]).unwrap();
        if only_features {
            let feats: Vec<String> = ndelta::words_features(&base, &new).iter().map(ToString::to_string).collect();
            println!("{}\t{}\t{}", f[0], f[2], feats.join("\t"));
            continue;
        }
        let t = std::time::Instant::now();
        let plain = ndelta::encode_with(&base[..], &new, options);
        let tp = t.elapsed().as_micros();
        let t = std::time::Instant::now();
        let words = ndelta::words_encode(&base, &new, options);
        let tw = t.elapsed().as_micros();
        let feats = ndelta::words_features(&base, &new);
        let wl = words.as_ref().map_or(0, |w| {
            assert!(ndelta::decode(&base[..], w).unwrap() == new, "round trip {}", f[2]);
            w.len()
        });
        // DUMP=<dir> keeps both deltas as <dir>/<line number>.{p,w}.
        if let Ok(dir) = std::env::var("DUMP") {
            std::fs::write(format!("{dir}/{n}.p"), &plain).unwrap();
            if let Some(w) = &words {
                std::fs::write(format!("{dir}/{n}.w"), w).unwrap();
            }
        }
        let feats: Vec<String> = feats.iter().map(ToString::to_string).collect();
        println!("{}\t{}\t{}\t{}\t{tp}\t{tw}\t{}", f[0], f[2], plain.len(), wl, feats.join("\t"));
    }
}

/// Without the research build: says how to make one.
#[cfg(not(ndelta_research))]
fn main() {
    eprintln!("wordsbench needs a research build: RUSTFLAGS=\"--cfg ndelta_knobs --cfg ndelta_research\"");
}
