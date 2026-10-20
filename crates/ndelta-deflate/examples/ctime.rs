//! Research tool: `ctime FILE...`: for every deflate stream of each FILE that corrections
//! rebuild, their size, the time to make them and a hash of them (to compare builds).
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stdout)]

#[path = "shared/streams.rs"]
mod streams;

fn main() {
    let mut total = (0usize, 0f64);
    for f in std::env::args().skip(1) {
        let data = std::fs::read(&f).unwrap();
        let found = if f.ends_with(".deflate") { vec![data] } else { streams::streams(&data).into_iter().map(|s| s.raw).collect() };
        for (k, raw) in found.into_iter().enumerate() {
            let Ok(t) = ndelta_deflate::inflate::inflate_tokens(&raw, streams::LIMIT) else { continue };
            if t.plain.len() < 64 {
                continue;
            }
            let start = std::time::Instant::now();
            let c = ndelta_deflate::correct::corrections_inflated(&t, &raw);
            let s = start.elapsed().as_secs_f64();
            let (len, h) = c.map_or((0, 0), |c| (c.len(), c.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3))));
            total.0 += len;
            total.1 += s;
            println!("{f}#{k} plain {} corr {len} {h:016x} {s:.3}s", t.plain.len());
        }
    }
    println!("total corr {} time {:.2}s", total.0, total.1);
}
