//! Research: decodes `delta` against `base` REPS times (for profiles); with delta `dict` or
//! `restore`, builds the base's dictionary (and restores the rewritten base).

#![allow(clippy::print_stdout, clippy::unwrap_used)]

#[cfg(ndelta_research)]
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let base = std::fs::read(&a[1]).unwrap();
    let reps: usize = a.get(3).map_or(100, |r| r.parse().unwrap());
    let mut n = 0;
    if a[2] == "dict" || a[2] == "restore" {
        for _ in 0..reps {
            n += ndelta::words_dict(&base, u8::from(a[2] == "restore"));
        }
    } else {
        let delta = std::fs::read(&a[2]).unwrap();
        for _ in 0..reps {
            n += ndelta::decode(&base[..], &delta).unwrap().len();
        }
    }
    println!("{n}");
}

/// Without the research build: says how to make one.
#[cfg(not(ndelta_research))]
fn main() {
    eprintln!("wordsdec needs a research build: RUSTFLAGS=\"--cfg ndelta_knobs --cfg ndelta_research\"");
}
