//! Decodes a .zst file to standard output (differential checks against the zstd tool).

#![allow(clippy::print_stderr)]

use std::io::Write;

fn main() {
    let path = std::env::args().nth(1).expect("usage: unzstd FILE");
    let data = std::fs::read(&path).expect("read");
    match ndelta_zstd::decode(&data, usize::try_from(1u64 << 34).unwrap_or(usize::MAX)) {
        Ok(out) => std::io::stdout().write_all(&out).expect("write"),
        Err(e) => {
            eprintln!("{path}: {e}");
            std::process::exit(1);
        }
    }
}
