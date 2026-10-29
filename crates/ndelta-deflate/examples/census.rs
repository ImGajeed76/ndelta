//! Research tool: `census FILE...`: the deflate streams of 64 KiB of plain text or more in
//! each FILE by how they rebuild: zlib's settings, or corrections (their size and the time to
//! rebuild from them, best of two, one after another and with the guesses made ahead on 8
//! threads), with totals.
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stdout, clippy::cast_precision_loss, clippy::manual_assert_eq)]

#[path = "shared/streams.rs"]
mod streams;

use std::time::Instant;

fn main() {
    let (mut zlib, mut zlib_bytes, mut corr, mut corr_bytes, mut corr_t, mut none) = (0, 0usize, 0, 0usize, 0f64, 0);
    let mut corr_par = 0f64;
    for f in std::env::args().skip(1) {
        let data = std::fs::read(&f).unwrap();
        for s in streams::streams(&data) {
            let Ok(t) = ndelta_deflate::inflate::inflate_tokens(&s.raw, streams::LIMIT) else { continue };
            if t.plain.len() < 64 << 10 {
                continue;
            }
            if ndelta_deflate::zlib::find_recipe(&t, &s.raw).is_some() {
                zlib += 1;
                zlib_bytes += t.plain.len();
                continue;
            }
            let Some(c) = ndelta_deflate::correct::corrections_inflated(&t, &s.raw) else {
                none += 1;
                continue;
            };
            let (mut best, mut best_par) = (f64::MAX, f64::MAX);
            let piece = t.plain.len().div_ceil(8);
            for _ in 0..2 {
                let start = Instant::now();
                let back = ndelta_deflate::correct::rebuild(&t.plain, &c).unwrap();
                best = best.min(start.elapsed().as_secs_f64());
                assert!(back == s.raw);
                let start = Instant::now();
                let back = ndelta_deflate::correct::rebuild_reusing_with(&t.plain, &c, None, piece, |n, g| {
                    std::thread::scope(|sc| {
                        let hs: Vec<_> = (0..n).map(|k| sc.spawn(move || g(k))).collect();
                        hs.into_iter().map(|h| h.join().unwrap()).collect()
                    })
                })
                .unwrap();
                best_par = best_par.min(start.elapsed().as_secs_f64());
                assert!(back == s.raw, "MISMATCH with guesses ahead: {f}");
            }
            corr += 1;
            corr_bytes += t.plain.len();
            corr_t += best;
            corr_par += best_par;
            println!("corrected {:>10} plain, {:>8} corrections, {:.4} s -> {:.4} s ({:.1}x) {} {} {}", t.plain.len(), c.len(), best, best_par, best / best_par, s.kind, f, s.name);
        }
    }
    println!(
        "zlib {zlib} streams ({:.1} MB); corrected {corr} ({:.1} MB, rebuilt in {corr_t:.2} s, {:.1} MB/s; with guesses ahead {corr_par:.2} s); neither {none}",
        zlib_bytes as f64 / 1e6,
        corr_bytes as f64 / 1e6,
        corr_bytes as f64 / corr_t / 1e6
    );
}
