//! Times our compression of a file as `zstd -<level> -T1` reading a pipe would write it
//! (libzstd 1.5.7, or 1.5.6 with `LEVEL@156`).
//! Usage: zenc LEVEL[@156] FILE [OUT]

#![allow(clippy::print_stdout, clippy::unwrap_used, clippy::cast_precision_loss)]

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (level, version) = match args[0].split_once('@') {
        Some((l, _)) => (l.parse().unwrap(), ndelta_zstd::Libzstd::V1_5_6),
        None => (args[0].parse().unwrap(), ndelta_zstd::Libzstd::V1_5_7),
    };
    let src = std::fs::read(&args[1]).unwrap();
    let start = std::time::Instant::now();
    let out = ndelta_zstd::compress_stream(&src, level, version).unwrap();
    let secs = start.elapsed().as_secs_f64();
    println!("{} -> {} bytes in {secs:.2} s ({:.2} MB/s)", src.len(), out.len(), src.len() as f64 / secs / 1e6);
    if let Some(path) = args.get(2) {
        std::fs::write(path, out).unwrap();
    }
}
