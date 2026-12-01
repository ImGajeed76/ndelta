//! Research: a zstd frame of NEW after BASE as prefix (patch-from), its size, encode and decode
//! times. Usage: zafter LEVEL BASE NEW

#![allow(clippy::print_stdout, clippy::unwrap_used)]

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let level: i32 = args[0].parse().unwrap();
    let base = std::fs::read(&args[1]).unwrap();
    let new = std::fs::read(&args[2]).unwrap();
    let t = std::time::Instant::now();
    let frame = ndelta_zstd::compress_after(&base, &new, level).unwrap();
    let enc = t.elapsed().as_secs_f64();
    let t = std::time::Instant::now();
    let mut back = Vec::new();
    for _ in 0..5 {
        back = ndelta_zstd::decode_after(&base, &frame, usize::MAX).unwrap();
    }
    let dec = t.elapsed().as_secs_f64() / 5.0;
    assert!(back == new, "round trip");
    if let Some(path) = args.get(3) {
        std::fs::write(path, &frame).unwrap();
    }
    println!("{} -> {} bytes, encode {enc:.2} s, decode {:.1} ms", new.len(), frame.len(), dec * 1e3);
}
