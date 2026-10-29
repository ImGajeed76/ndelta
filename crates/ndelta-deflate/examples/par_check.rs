//! Research tool: `par_check [--threads N] FILE...`: for every deflate stream of each FILE
//! that zlib's settings rebuild with lazy matching (levels 4–9), whether `deflate_parallel`
//! gives its bytes (pieces of 64 KiB, run one after another), and the time of `deflate`
//! against `deflate_parallel` on N threads (one piece per thread; best of three).
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stdout, clippy::cast_precision_loss)]

#[path = "shared/streams.rs"]
mod streams;

use ndelta_deflate::zlib::{Piece, Settings, deflate, deflate_parallel, find_inflated};
use std::time::Instant;

fn best<T>(f: impl Fn() -> T) -> (T, f64) {
    let mut t = f64::MAX;
    let mut out = None;
    for _ in 0..3 {
        let start = Instant::now();
        out = Some(f());
        t = t.min(start.elapsed().as_secs_f64());
    }
    (out.unwrap(), t)
}

fn threaded<'a>(n: usize, f: &(dyn Fn(usize) -> Piece<'a> + Sync)) -> Vec<Piece<'a>> {
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..n).map(|k| s.spawn(move || f(k))).collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    })
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut threads = 8;
    if args.first().is_some_and(|a| a == "--threads") {
        threads = args[1].parse().unwrap();
        args.drain(..2);
    }
    let (mut streams_n, mut bad, mut bytes, mut t_seq, mut t_par) = (0, 0, 0usize, 0f64, 0f64);
    for f in &args {
        let data = std::fs::read(f).unwrap();
        for s in streams::streams(&data) {
            let Ok(t) = ndelta_deflate::inflate::inflate_tokens(&s.raw, streams::LIMIT) else { continue };
            if t.plain.len() < 128 << 10 {
                continue;
            }
            let Some(settings): Option<Settings> = find_inflated(&t, &s.raw) else { continue };
            if settings.level < 4 {
                continue;
            }
            streams_n += 1;
            let exact = deflate_parallel(&t.plain, settings, 1 << 16, |n, g| (0..n).map(g).collect()) == s.raw;
            if !exact {
                bad += 1;
                println!("MISMATCH {f} {} {settings:?}", s.name);
            }
            let piece = t.plain.len().div_ceil(threads).max(1 << 15);
            let (a, ta) = best(|| deflate(&t.plain, settings));
            let (b, tb) = best(|| deflate_parallel(&t.plain, settings, piece, threaded));
            assert!(a == b && a == s.raw);
            bytes += t.plain.len();
            t_seq += ta;
            t_par += tb;
            println!("{:>10} L{} {:6.3} s -> {:6.3} s ({:4.1}x) {f} {}", t.plain.len(), settings.level, ta, tb, ta / tb, s.name);
        }
    }
    println!("{streams_n} streams, {bad} mismatches, {bytes} plain bytes: {t_seq:.3} s -> {t_par:.3} s ({:.2}x) on {threads} threads", t_seq / t_par);
}
