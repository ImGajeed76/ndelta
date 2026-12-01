//! Research tool: `zseqreuse BASE.zst NEW.zst`: how many of NEW's sequences the base frame
//! made too, for the same bytes: a sequence counts when the base has one with the same
//! literal length, match length and offset over the same literal and match bytes (and the
//! same bytes at the match's source). Shares by count and by content covered, and how the
//! rest is spread (runs of sequences the base does not have).
#![allow(clippy::print_stdout, clippy::unwrap_used, clippy::cast_precision_loss)]

#[cfg(ndelta_research)]
use std::collections::HashSet;

#[cfg(ndelta_research)]
fn hash(parts: &[&[u8]], nums: [u64; 3]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for n in nums {
        h = (h ^ n).wrapping_mul(0x100_0000_01b3);
    }
    for p in parts {
        for &b in *p {
            h = (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
        }
        h = h.rotate_left(17);
    }
    h
}

/// Every sequence of a frame with its key, and the decoded content.
#[cfg(ndelta_research)]
fn keys(frame: &[u8]) -> (Vec<(u64, usize)>, Vec<u8>) {
    let content = ndelta_zstd::decode(frame, 1 << 31).unwrap();
    let starts = ndelta_zstd::block_starts(frame);
    let mut out = Vec::new();
    for (k, &(_, at)) in starts.iter().enumerate() {
        let mut pos = at;
        for (ll, ml, off) in ndelta_zstd::block_sequences(frame, k) {
            let (ll, ml) = (ll as usize, ml as usize);
            let m = pos + ll;
            // The source's bytes as far as the match reads them (the same choice needs them).
            let src = &content[m - off..(m - off + ml).min(content.len())];
            let key = hash(&[&content[pos..m + ml], src], [ll as u64, ml as u64, off as u64]);
            out.push((key, ll + ml));
            pos = m + ml;
        }
    }
    (out, content)
}

#[cfg(not(ndelta_research))]
fn main() {
    eprintln!("zseqreuse needs a research build: RUSTFLAGS=\"--cfg ndelta_knobs --cfg ndelta_research\"");
}

#[cfg(ndelta_research)]
fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let (base, new) = (std::fs::read(&a[0]).unwrap(), std::fs::read(&a[1]).unwrap());
    let (bk, _) = keys(&base);
    let (nk, content) = keys(&new);
    let set: HashSet<u64> = bk.iter().map(|k| k.0).collect();
    let (mut same, mut same_bytes, mut runs, mut in_run) = (0usize, 0usize, 0usize, false);
    for &(k, len) in &nk {
        if set.contains(&k) {
            same += 1;
            same_bytes += len;
            in_run = false;
        } else if !in_run {
            runs += 1;
            in_run = true;
        }
    }
    println!(
        "{} -> {}: {} sequences, {:.1}% the base's ({:.1}% of {} content bytes); other sequences in {} runs; frame {} bytes",
        a[0],
        a[1],
        nk.len(),
        100.0 * same as f64 / nk.len() as f64,
        100.0 * same_bytes as f64 / content.len() as f64,
        content.len(),
        runs,
        new.len()
    );
}
