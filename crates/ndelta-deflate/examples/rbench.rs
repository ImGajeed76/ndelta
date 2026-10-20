//! Research tool: `rbench FILE [N]`: time to rebuild the N-th deflate stream of FILE from its
//! corrections (best of three), and their size.
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stdout, clippy::cast_precision_loss)]
#[path = "shared/streams.rs"]
mod streams;
fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let data = std::fs::read(&a[0]).unwrap();
    let raw = if a[0].ends_with(".deflate") { data } else { streams::streams(&data).into_iter().nth(a.get(1).map_or(0, |x| x.parse().unwrap())).unwrap().raw };
    let t = ndelta_deflate::inflate::inflate_tokens(&raw, streams::LIMIT).unwrap();
    let start = std::time::Instant::now();
    let c = ndelta_deflate::correct::corrections_inflated(&t, &raw).unwrap();
    let make = start.elapsed().as_secs_f64();
    let mut best = f64::MAX;
    for _ in 0..3 {
        let start = std::time::Instant::now();
        assert_eq!(ndelta_deflate::correct::rebuild(&t.plain, &c).unwrap(), raw);
        best = best.min(start.elapsed().as_secs_f64());
    }
    println!("plain {} corrections {} make {make:.3}s rebuild {best:.3}s ({:.1} MB/s)", t.plain.len(), c.len(), t.plain.len() as f64 / 1e6 / best);
}
