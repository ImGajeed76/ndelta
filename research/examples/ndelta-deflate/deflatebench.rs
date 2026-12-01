//! Research tool: `deflatebench FILE...` deflates each file at levels 1, 6 and 9 (best of three),
//! in MB/s of plain text.
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stdout, clippy::cast_precision_loss)]
use std::fmt::Write as _;

use ndelta_deflate::zlib::{Settings, deflate};

fn main() {
    for path in std::env::args().skip(1) {
        let plain = std::fs::read(&path).unwrap();
        let mut line = format!("{path}: {} bytes", plain.len());
        for level in [1u8, 6, 9] {
            let s = Settings { level, ..Settings::default() };
            let mut t = f64::MAX;
            for _ in 0..3 {
                let start = std::time::Instant::now();
                std::hint::black_box(deflate(&plain, s));
                t = t.min(start.elapsed().as_secs_f64());
            }
            let _ = write!(line, "  L{level} {:.0} MB/s", plain.len() as f64 / 1e6 / t);
        }
        println!("{line}");
    }
}
