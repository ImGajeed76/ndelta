//! `zdeflate FILE LEVEL MEM WBITS STRATEGY`: the raw deflate stream of FILE on stdout; with
//! `-c STREAM` instead of writing, whether it reproduces STREAM (exit code). A research tool.
#![allow(clippy::unwrap_used, missing_docs)]
use std::io::Write;
use ndelta_deflate::zlib::{Settings, Strategy, Tool, deflate, reproduces};

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let plain = std::fs::read(&a[0]).unwrap();
    let n = |i: usize| a[i].parse::<u8>().unwrap();
    let s = Settings { level: n(1), mem_level: n(2), window_bits: n(3), strategy: Strategy::ALL[usize::from(n(4))], tool: Tool::Zlib };
    if a.len() > 6 && a[5] == "-c" {
        let stream = std::fs::read(&a[6]).unwrap();
        std::process::exit(i32::from(!reproduces(&plain, s, &stream)));
    }
    std::io::stdout().write_all(&deflate(&plain, s)).unwrap();
}
