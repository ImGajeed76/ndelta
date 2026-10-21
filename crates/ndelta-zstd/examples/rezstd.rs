//! Rebuilds `.zst` files: decodes each, compresses the content again as `zstd -<level> -T0`
//! reading a pipe would (libzstd 1.5.7, then 1.5.6), and reports whether the bytes match.
//! Usage: rezstd LEVEL[,LEVEL...] FILE...

#![allow(clippy::print_stdout, clippy::unwrap_used)]

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let levels: Vec<i32> = args[0].split(',').map(|l| l.parse().unwrap()).collect();
    let (mut same, mut total) = (0, 0);
    for path in &args[1..] {
        let file = std::fs::read(path).unwrap();
        let content = ndelta_zstd::decode(&file, usize::MAX).unwrap();
        let start = std::time::Instant::now();
        let versions = [ndelta_zstd::Libzstd::V1_5_7, ndelta_zstd::Libzstd::V1_5_6];
        let hit = levels.iter().flat_map(|&l| versions.iter().map(move |&v| (l, v))).find(|&(l, v)| {
            ndelta_zstd::compress_stream(&content, l, v).as_deref() == Some(&file[..])
        });
        total += 1;
        if hit.is_some() {
            same += 1;
        }
        println!(
            "{path}: {} -> {} bytes, {} ({:.2} s)",
            content.len(),
            file.len(),
            hit.map_or_else(|| "no match".to_string(), |(l, v)| format!("level {l} {v:?} exact")),
            start.elapsed().as_secs_f64()
        );
    }
    println!("{same} of {total} rebuilt exactly");
}
