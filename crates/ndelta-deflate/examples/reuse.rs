//! Research tool: `reuse BASE NEW [N [M]]`: corrections of the N-th deflate stream of NEW
//! with and without the tokens of the M-th of BASE, their sizes, and the time to rebuild.
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stdout, clippy::cast_precision_loss)]

#[path = "shared/streams.rs"]
mod streams;

fn time<T>(f: impl Fn() -> T) -> (T, f64) {
    let mut best = f64::MAX;
    let mut out = None;
    for _ in 0..3 {
        let start = std::time::Instant::now();
        out = Some(f());
        best = best.min(start.elapsed().as_secs_f64());
    }
    (out.unwrap(), best)
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let pick = |f: &str, k: usize| streams::streams(&std::fs::read(f).unwrap()).into_iter().nth(k).unwrap().raw;
    let n = a.get(2).map_or(0, |x| x.parse().unwrap());
    let raw = pick(&a[1], n);
    let base_raw = pick(&a[0], a.get(3).map_or(n, |x| x.parse().unwrap()));
    let t = ndelta_deflate::inflate::inflate_tokens(&raw, streams::LIMIT).unwrap();
    let b = ndelta_deflate::inflate::inflate_tokens(&base_raw, streams::LIMIT).unwrap();
    let start = std::time::Instant::now();
    let plain = ndelta_deflate::correct::corrections_inflated(&t, &raw).unwrap();
    let make_plain = start.elapsed().as_secs_f64();
    let start = std::time::Instant::now();
    let base = ndelta_deflate::correct::Base::new(&b).unwrap();
    let reusing = ndelta_deflate::correct::corrections_reusing(&t, &raw, Some(&base)).unwrap();
    let make_reusing = start.elapsed().as_secs_f64();
    let (_, inflate_base) = time(|| {
        let b = ndelta_deflate::inflate::inflate_tokens(&base_raw, streams::LIMIT).unwrap();
        ndelta_deflate::correct::Base::new(&b).is_some()
    });
    let (back, r_plain) = time(|| ndelta_deflate::correct::rebuild(&t.plain, &plain).unwrap());
    assert_eq!(back, raw);
    let (back, r_reusing) = time(|| ndelta_deflate::correct::rebuild_reusing(&t.plain, &reusing, Some(&base)).unwrap());
    assert_eq!(back, raw);
    println!(
        "plain {} tokens {} | corrections {} -> {} (reuses {}) | make {make_plain:.3}s -> {make_reusing:.3}s | rebuild {r_plain:.3}s -> {r_reusing:.3}s (+ base inflate and table {inflate_base:.3}s)",
        t.plain.len(),
        t.tokens.len(),
        plain.len(),
        reusing.len(),
        ndelta_deflate::correct::reuses(&reusing)
    );
}
