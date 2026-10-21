//! Decodes a .zst file with our decoder and reports the result.
#![allow(clippy::print_stdout, clippy::unwrap_used)]
fn main() {
    let path = std::env::args().nth(1).unwrap();
    let d = std::fs::read(&path).unwrap();
    let mut out = Vec::new();
    let r = ndelta_zstd::decode_frame(&d, 2 << 30, &mut out);
    println!("{path}: {r:?}, {} bytes out of {}", out.len(), d.len());
}
