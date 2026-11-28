#![no_main]
//! Container and segmented deltas built from the input's choices (pieces of every kind, with
//! plain texts up to 1 MiB, compressor levels and settings, archive entries around them),
//! decoded under memory limits: within the contract of `DecodeOptions::max_memory`, the same on
//! 1 and 4 threads.

use libfuzzer_sys::fuzz_target;

#[path = "oracle.rs"]
mod oracle;

fn varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v & 0x7f) as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// The input as a stream of choices (zeros once it ends).
struct Choices<'a>(&'a [u8]);

impl Choices<'_> {
    fn byte(&mut self) -> u8 {
        let (&b, rest) = self.0.split_first().unwrap_or((&0, &[]));
        self.0 = rest;
        b
    }
    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[usize::from(self.byte()) % of.len()]
    }
}

/// `len` bytes of zeros, text or noise.
fn plain(kind: u8, len: usize, seed: u8) -> Vec<u8> {
    let mut x = u64::from(seed) | 1;
    (0..len)
        .map(|i| match kind % 3 {
            0 => 0,
            1 => b"the quick brown fox jumps over the lazy dog\n"[i % 44],
            _ => {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 56) as u8
            }
        })
        .collect()
}

/// A container delta of `pieces` (kind, plain text, own bytes) after raw bytes, against the
/// empty base.
fn container(c: &mut Choices<'_>) -> (Vec<u8>, usize) {
    let flags = c.pick(&[0u64, 8, 16, 24, 64, 72, 88]);
    let mut pieces = Vec::new();
    for _ in 0..1 + c.byte() % 5 {
        let kind = c.pick(&[1u64, 9, 3, 5, 6]);
        let len = c.pick(&[0usize, 1, 6, 7, 1000, 64 << 10, 1 << 20]);
        let p = plain(c.byte(), len, c.byte());
        let extra = match kind {
            1 => {
                let mut e = vec![c.byte() % 10 | c.byte() & 0x80, c.pick(&[0, 1, 4, 10])];
                varint(&mut e, c.pick(&[0u64, 1, 5, 6, 4096, 1 << 16]));
                e
            }
            9 => vec![c.pick(&[3, 4, 16, 18, 19, 20, 21]), c.byte() % 2],
            3 => vec![c.byte(), c.byte()],
            _ => (0..c.byte() % 16).map(|_| c.byte()).collect(),
        };
        pieces.push((kind, p, extra));
    }
    let raw = plain(c.byte(), c.pick(&[0usize, 10, 4096]), 3);
    let mut body = Vec::new();
    for (_, p, _) in &pieces {
        body.extend_from_slice(p);
    }
    body.extend_from_slice(&raw);
    for (_, _, e) in &pieces {
        body.extend_from_slice(e);
    }
    let new_len = c.pick(&[64usize, 4096, 1 << 16, 1 << 20, 4 << 20]);
    let mut delta = vec![0x40];
    for v in [flags, new_len as u64, pieces.len() as u64] {
        varint(&mut delta, v);
    }
    for (kind, p, e) in &pieces {
        for v in [0, *kind, p.len() as u64, e.len() as u64] {
            varint(&mut delta, v);
        }
    }
    delta.extend_from_slice(&ndelta::encode_with(b"", &body, ndelta::Options::level(1).check(false)));
    (delta, new_len)
}

fuzz_target!(|data: &[u8]| {
    let mut c = Choices(data);
    let m = c.pick(&[4usize << 10, 64 << 10, 1 << 20, 16 << 20]);
    let (one, len) = container(&mut c);
    // Alone, or as each of several archive entries of a segmented delta.
    let entries = usize::from(c.byte() % 4) * 2;
    let (delta, out) = if entries == 0 {
        (one, len)
    } else {
        let log = c.pick(&[16u64, 20]);
        let segment = 1usize << log;
        let total = entries * segment;
        let mut d = Vec::new();
        varint(&mut d, (total as u64) << 1 << 4 | 2 << 2 | 0b10);
        varint(&mut d, log);
        for _ in 0..entries {
            let mut body = vec![0];
            body.extend_from_slice(&one);
            for v in [0, (body.len() as u64) << 2 | 2, 1, 2] {
                varint(&mut d, v);
            }
            d.extend_from_slice(&body);
        }
        (d, total)
    };
    let opts = ndelta::DecodeOptions::default().max_output(out).max_memory(Some(m)).xz_memory(Some(64 << 20));
    let sizes = (0, 0, delta.len(), out);
    let r1 = oracle::within("memory", (m, 1), sizes, || ndelta::decode_with(b"", &delta, opts.threads(1)));
    let r4 = oracle::within("memory", (m, 4), sizes, || ndelta::decode_with(b"", &delta, opts.threads(4)));
    assert!(r1 == r4, "1 and 4 threads differ: {:?} {:?}", r1.as_ref().map(Vec::len), r4.as_ref().map(Vec::len));
});
