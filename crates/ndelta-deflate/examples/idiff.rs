//! Research tool: `idiff FILE...` prints a digest of everything the inflaters return (plain
//! text, consumed bytes, tail bits, blocks, tokens, packed tokens, the error) for every deflate
//! stream of each FILE at several limits, and for inflating at every offset of the file's
//! first 64 KiB and at offsets spread over the rest (mostly not deflate: the error paths).
//! Two builds that print the same lines inflate the same.
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stdout)]

#[path = "shared/streams.rs"]
mod streams;

use ndelta_deflate::inflate::{inflate, inflate_packed, inflate_sized, inflate_tokens};
use std::hash::{DefaultHasher, Hash, Hasher};

fn digest(data: &[u8], limit: usize) -> u64 {
    let mut h = DefaultHasher::new();
    let s = inflate(data, limit);
    match &s {
        Ok(s) => (&s.plain, s.consumed, s.tail_bits).hash(&mut h),
        Err(e) => format!("{e:?}").hash(&mut h),
    }
    match inflate_sized(data, limit, limit / 3) {
        Ok(t) => (&t.plain, t.consumed, t.tail_bits).hash(&mut h),
        Err(e) => format!("{e:?}").hash(&mut h),
    }
    match inflate_tokens(data, limit) {
        Ok(t) => (&t.plain, t.consumed, t.tail_bits, format!("{:?}", t.blocks), format!("{:?}", t.tokens), t.long_258).hash(&mut h),
        Err(e) => format!("{e:?}").hash(&mut h),
    }
    match inflate_packed(data, limit) {
        Ok(p) => p.hash(&mut h),
        Err(e) => format!("{e:?}").hash(&mut h),
    }
    h.finish()
}

fn main() {
    for path in std::env::args().skip(1) {
        let data = std::fs::read(&path).unwrap();
        let mut all = DefaultHasher::new();
        let mut n = 0;
        for s in streams::streams(&data) {
            let plain = inflate(&s.raw, streams::LIMIT).map_or(0, |s| s.plain.len());
            for limit in [streams::LIMIT, plain, plain.saturating_sub(1), plain / 2, 300, 1] {
                digest(&s.raw, limit).hash(&mut all);
            }
            n += 1;
        }
        let head = data.len().min(1 << 16);
        let step = (data.len() / 4096).max(1);
        let offsets = (0..head).chain((head..data.len()).step_by(step));
        let mut m = 0;
        for at in offsets {
            for limit in [1 << 16, 100] {
                digest(&data[at..], limit).hash(&mut all);
            }
            m += 1;
        }
        println!("{path} streams {n} offsets {m} digest {:016x}", all.finish());
    }
}
