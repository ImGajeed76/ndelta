//! Suffix array time against divsufsort, in process: `sabench FILE... [--rounds N]`.

#![allow(clippy::print_stdout, clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::cast_possible_wrap)]

use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rounds = 3;
    for path in &args {
        let data = std::fs::read(path).expect("read");
        let (mut ours, mut theirs) = (f64::MAX, f64::MAX);
        for _ in 0..rounds {
            let t = Instant::now();
            let sa = ndelta_sais::suffix_array(&data);
            ours = ours.min(t.elapsed().as_secs_f64());
            let t = Instant::now();
            let mut reference = vec![0i32; data.len()];
            divsufsort::sort_in_place(&data, &mut reference);
            theirs = theirs.min(t.elapsed().as_secs_f64());
            assert!(sa.iter().zip(&reference).all(|(&a, &b)| a as i32 == b), "{path}: suffix arrays differ");
        }
        let mb = data.len() as f64 / 1e6;
        println!("{path}: {mb:.1} MB, ours {:.0} ms, divsufsort {:.0} ms, {:.2}x", ours * 1e3, theirs * 1e3, ours / theirs);
    }
}
