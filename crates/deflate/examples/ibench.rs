//! Research tool: `ibench RAW...` inflates raw deflate files with this crate (with and
//! without tokens) and miniz_oxide, best of five, in MB/s of plain text.
#![allow(clippy::unwrap_used, clippy::many_single_char_names, clippy::doc_markdown, missing_docs, clippy::print_stdout, clippy::cast_precision_loss)]
use std::time::Instant;

fn best(mut f: impl FnMut() -> usize) -> (f64, usize) {
    let mut t = f64::MAX;
    let mut n = 0;
    for _ in 0..5 {
        let s = Instant::now();
        n = f();
        t = t.min(s.elapsed().as_secs_f64());
    }
    (t, n)
}

fn main() {
    let only = std::env::var("IMPL").ok();
    for path in std::env::args().skip(1) {
        let raw = std::fs::read(&path).unwrap();
        if let Some(which) = &only {
            for _ in 0..20 {
                let n = match which.as_str() {
                    "ours" => ndelta_deflate::inflate::inflate(&raw, 1 << 30).unwrap().plain.len(),
                    "tokens" => ndelta_deflate::inflate::inflate_tokens(&raw, 1 << 30).unwrap().plain.len(),
                    _ => miniz_oxide::inflate::decompress_to_vec(&raw).unwrap().len(),
                };
                std::hint::black_box(n);
            }
            continue;
        }
        let (a, n) = best(|| ndelta_deflate::inflate::inflate(&raw, 1 << 30).unwrap().plain.len());
        let (b, _) = best(|| ndelta_deflate::inflate::inflate_tokens(&raw, 1 << 30).unwrap().plain.len());
        let (c, m) = best(|| miniz_oxide::inflate::decompress_to_vec(&raw).unwrap().len());
        assert_eq!(n, m);
        let mb = n as f64 / 1e6;
        println!("{path}: {n} bytes  ours {:.0} MB/s  with tokens {:.0} MB/s  miniz_oxide {:.0} MB/s", mb / a, mb / b, mb / c);
    }
}
