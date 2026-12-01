//! Research: why a delta after the version before joined with the earlier versions the history
//! encoder picks can be larger than after the version before alone. For each version of a
//! chain (after the last 16) where the encoder joins versions, prints a JSON line with the
//! sizes and price statistics of the delta after the version before alone ("a"), the joined
//! base ("j") and the controls named in `VARIANTS` (comma-separated): "dup" (the version
//! before twice), "rand" (the version before, then random bytes as long as the others), "far"
//! (the picked versions oldest first, the version before last), "pre" (the others first),
//! "pcs" / "pcs0" (the version before, then only the runs of lines of the picked versions that
//! the new version has and the version before lacks, with / without a line around them). Also
//! how many fingerprints of the new version the version before lacks ("missing") and the
//! picked versions hold ("supplied"). `ONLY=k` looks at version k alone.
//! Usage: histdiag <level> <dir with v0..vN>...

#![allow(clippy::print_stdout, clippy::unwrap_used, clippy::format_push_string, clippy::cast_possible_truncation)]

#[cfg(ndelta_research)]
fn run(base: &[u8], new: &[u8], options: ndelta::Options) -> (usize, [u64; 32]) {
    let _ = ndelta::stats::take();
    let len = ndelta::encode_with(base, new, options).len();
    (len, ndelta::stats::take())
}

#[cfg(ndelta_research)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let level: u8 = args[0].parse().unwrap();
    let variants: Vec<String> = std::env::var("VARIANTS").unwrap_or_default().split(',').filter(|s| !s.is_empty()).map(str::to_owned).collect();
    let options = ndelta::Options::level(level).threads(1);
    for dir in &args[1..] {
        let dir = std::path::Path::new(dir);
        let mut versions = Vec::new();
        while let Ok(v) = std::fs::read(dir.join(format!("v{}", versions.len()))) {
            versions.push(v);
        }
        let only: Option<usize> = std::env::var("ONLY").ok().and_then(|k| k.parse().ok());
        for k in 1..versions.len() {
            if only.is_some_and(|o| o != k) {
                continue;
            }
            let new = &versions[k];
            let window: Vec<&[u8]> = versions[k.saturating_sub(16)..k].iter().map(Vec::as_slice).collect();
            let (backs, missing, supplied) = ndelta::research_backs(&window, new);
            if backs.len() < 2 {
                continue;
            }
            let n = window.len();
            let before = window[n - 1];
            let others: Vec<u8> = backs[1..].iter().flat_map(|&b| window[n - b].iter().copied()).collect();
            let joined = [before, &others[..]].concat();
            let mut out = format!("{{\"chain\":\"{}\",\"k\":{k},\"new\":{},\"before\":{},\"joined\":{},\"backs\":{backs:?},\"missing\":{missing},\"supplied\":{supplied}", dir.display(), new.len(), before.len(), joined.len());
            for (name, base) in [("a", before.to_vec()), ("j", joined.clone())] {
                let (len, st) = run(&base, new, options);
                out += &format!(",\"{name}\":[{len},{st:?}]");
            }
            for v in &variants {
                let base: Vec<u8> = match v.as_str() {
                    "dup" => [before, before].concat(),
                    "rand" => {
                        let mut x = 0x9e37_79b9_7f4a_7c15u64;
                        let pad: Vec<u8> = (0..others.len()).map(|_| {
                            x ^= x << 13;
                            x ^= x >> 7;
                            x ^= x << 17;
                            (x >> 24) as u8
                        }).collect();
                        [before, &pad[..]].concat()
                    }
                    "far" => {
                        let parts: Vec<&[u8]> = backs.iter().rev().map(|&b| window[n - b]).collect();
                        parts.concat()
                    }
                    "pre" => [&others[..], before].concat(),
                    "pcs" | "pcs0" => {
                        // The version before, then the lines of the picked versions (nearest
                        // first) that the new version has and the version before lacks, with
                        // one line around each run ("pcs0": none), each line once.
                        let context = usize::from(v == "pcs");
                        let lines = |d: &[u8]| -> Vec<(usize, usize)> {
                            let mut out = Vec::new();
                            let mut start = 0;
                            for (i, &b) in d.iter().enumerate() {
                                if b == b'\n' {
                                    out.push((start, i + 1));
                                    start = i + 1;
                                }
                            }
                            if start < d.len() {
                                out.push((start, d.len()));
                            }
                            out
                        };
                        let had: std::collections::HashSet<&[u8]> = lines(before).iter().map(|&(a, b)| &before[a..b]).collect();
                        let mut wanted: std::collections::HashSet<&[u8]> = lines(new).iter().map(|&(a, b)| &new[a..b]).filter(|l| !had.contains(l)).collect();
                        let mut base = before.to_vec();
                        let mut pieces = 0;
                        for &b in &backs[1..] {
                            let v = window[n - b];
                            let ls = lines(v);
                            let hit: Vec<bool> = ls.iter().map(|&(a, b)| wanted.contains(&v[a..b])).collect();
                            let keep: Vec<bool> = (0..ls.len()).map(|i| (i.saturating_sub(context)..=(i + context).min(ls.len() - 1)).any(|j| hit[j])).collect();
                            let mut i = 0;
                            while i < ls.len() {
                                if keep[i] {
                                    let from = ls[i].0;
                                    while i < ls.len() && keep[i] {
                                        wanted.remove(&v[ls[i].0..ls[i].1]);
                                        i += 1;
                                    }
                                    base.extend_from_slice(&v[from..ls[i - 1].1]);
                                    pieces += 1;
                                } else {
                                    i += 1;
                                }
                            }
                        }
                        out += &format!(",\"{v}_n\":{pieces},\"{v}_len\":{}", base.len() - before.len());
                        base
                    }
                    _ => panic!("variant {v}"),
                };
                let (len, st) = run(&base, new, options);
                out += &format!(",\"{v}\":[{len},{st:?}]");
            }
            println!("{out}}}");
        }
    }
}

/// Without the research build: says how to make one.
#[cfg(not(ndelta_research))]
fn main() {
    eprintln!("histdiag needs a research build: RUSTFLAGS=\"--cfg ndelta_knobs --cfg ndelta_research\"");
}
