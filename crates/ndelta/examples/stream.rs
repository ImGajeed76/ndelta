//! Encodes one pair in memory and streamed, printing sizes, times and peak memory use.

#![allow(clippy::print_stdout, clippy::unwrap_used, clippy::cast_precision_loss)]

use std::time::Instant;

fn mb_s(bytes: usize, t: std::time::Duration) -> f64 {
    bytes as f64 / t.as_secs_f64() / 1e6
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let base = std::fs::read(&args[1]).unwrap();
    let new_path = &args[2];
    let new_len = std::fs::metadata(new_path).unwrap().len();
    let level = args.get(3).map_or(3, |l| l.parse().unwrap());
    let options = ndelta::Options::level(level);
    let mode = args.get(4).map_or("both", String::as_str);
    if mode != "stream" {
        let new = std::fs::read(new_path).unwrap();
        let t = Instant::now();
        let delta = ndelta::encode_with(&base, &new, options);
        let enc = t.elapsed();
        let t = Instant::now();
        let back = ndelta::decode(&base, &delta).unwrap();
        let dec = t.elapsed();
        assert!(back == new, "roundtrip failed");
        println!(
            "memory  delta {} enc {:.0} MB/s dec {:.0} MB/s",
            delta.len(),
            mb_s(new.len(), enc),
            mb_s(new.len(), dec)
        );
    }
    if mode != "memory" {
        let t = Instant::now();
        let mut delta = Vec::new();
        let file = std::io::BufReader::new(std::fs::File::open(new_path).unwrap());
        ndelta::encode_stream(&base, file, new_len, &mut delta, options).unwrap();
        let enc = t.elapsed();
        let t = Instant::now();
        let mut back = Vec::new();
        ndelta::decode_stream(&base, &delta[..], &mut back, ndelta::DecodeOptions::default()).unwrap();
        let dec = t.elapsed();
        assert!(back == std::fs::read(new_path).unwrap(), "roundtrip failed");
        println!(
            "stream  delta {} enc {:.0} MB/s dec {:.0} MB/s",
            delta.len(),
            mb_s(back.len(), enc),
            mb_s(back.len(), dec)
        );
    }
}
