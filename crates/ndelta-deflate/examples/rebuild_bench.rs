//! Research tool: `rebuild_bench PLAIN LEVEL MEM WBITS STRATEGY`: deflates PLAIN with zlib's
//! settings (this crate), then times rebuilding the stream from its plain text with this
//! crate and with preflate-rs (whose corrections it computes first), best of three.
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stdout, clippy::cast_precision_loss, clippy::many_single_char_names)]
use ndelta_deflate::zlib::{Settings, Strategy, Tool, deflate};
use std::time::Instant;

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let plain = std::fs::read(&a[0]).unwrap();
    let n = |i: usize| a[i].parse::<u8>().unwrap();
    let s = Settings { level: n(1), mem_level: n(2), window_bits: n(3), strategy: Strategy::ALL[usize::from(n(4))], tool: Tool::Zlib };
    let stream = deflate(&plain, s);
    let config = preflate_rs::PreflateConfig::default();
    let t0 = Instant::now();
    let (r, _) = preflate_rs::preflate_whole_deflate_stream(&stream, &config).unwrap();
    let analyse = t0.elapsed().as_secs_f64();
    let time = |f: &dyn Fn() -> Vec<u8>| {
        (0..3).map(|_| { let t = Instant::now(); assert_eq!(f(), stream); t.elapsed().as_secs_f64() }).fold(f64::MAX, f64::min)
    };
    let ours = time(&|| deflate(&plain, s));
    let theirs = time(&|| preflate_rs::recreate_whole_deflate_stream(&plain, &r.corrections).unwrap());
    println!("{} plain {} stream {}: ndelta-deflate {:.1} ms, preflate rebuild {:.1} ms (corrections {} bytes, analysis {:.1} ms)", a[0], plain.len(), stream.len(), ours * 1e3, theirs * 1e3, r.corrections.len(), analyse * 1e3);
}
