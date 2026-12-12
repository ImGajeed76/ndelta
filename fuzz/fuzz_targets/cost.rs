#![no_main]

//! The cost oracle (C24): the work an encode and a decode of aliasing shapes take, counted in
//! user-space instructions on one thread, grows at most 24 times for 8 times the shape (and a
//! fixed allowance) at one of two steps: work quadratic in the input grows 64 times at both. The shapes are where many
//! records, pieces or signatures point at the same data and each was processed again (council
//! rounds 16 and 17: DEX anchors and key maps, overlapping candidates of the container scan,
//! gzip names without their NUL, ARM64 code ranges named many times; C25: zstd raw blocks holding the
//! next frame, words of one key, PE `FuncInfo`s naming one map; C26: x86-64 code named many
//! times under shuffled approximate copies, words of one slot run), up to about 256 KB; each is
//! also decoded as the base of a container delta (its scan). A ratio, not a count a byte: the
//! fuzzing build's instrumentation multiplies the counts (about 25 times), not their growth.
//! Calibration: no real pair's work grew past it (C24 report).

use libfuzzer_sys::fuzz_target;

#[path = "counter.rs"]
mod counter;

/// Instructions the larger shape may take beyond 24 times the smaller one's: the scan's fixed
/// allowance (4 MiB walked) and start-up, instrumented.
const ALLOWANCE: u64 = 1_500_000_000;

fn put(d: &mut [u8], at: usize, v: usize) {
    d[at..at + 4].copy_from_slice(&(v as u32).to_le_bytes());
}

fn uleb(out: &mut Vec<u8>, mut v: usize) {
    while v >= 0x80 {
        out.push((v & 0x7f) as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// A DEX of `n` strings, types, fields and methods, one proto and `classes` class definitions
/// (class `k` of type `k`); where the class definitions start.
fn dex(n: usize, classes: usize) -> (Vec<u8>, usize) {
    let (str_off, type_off) = (0x70, 0x70 + 4 * n);
    let (proto_off, field_off) = (type_off + 4 * n, type_off + 4 * n + 12);
    let (method_off, class_off) = (field_off + 8 * n, field_off + 16 * n);
    let mut d = vec![0u8; class_off + 32 * classes];
    d[..8].copy_from_slice(b"dex\n035\0");
    for (k, (count, off)) in [(n, str_off), (n, type_off), (1, proto_off), (n, field_off), (n, method_off), (classes, class_off)].into_iter().enumerate() {
        put(&mut d, 0x38 + 8 * k, count);
        put(&mut d, 0x3c + 8 * k, off);
    }
    for i in 0..n {
        let at = d.len();
        put(&mut d, str_off + 4 * i, at);
        d.extend_from_slice(format!("\x06n{i:05}\0").as_bytes());
        put(&mut d, type_off + 4 * i, i);
        d[field_off + 8 * i..field_off + 8 * i + 2].copy_from_slice(&(i as u16).to_le_bytes());
        put(&mut d, field_off + 8 * i + 4, i);
        d[method_off + 8 * i..method_off + 8 * i + 2].copy_from_slice(&(i as u16).to_le_bytes());
        put(&mut d, method_off + 8 * i + 4, i);
    }
    for k in 0..classes {
        put(&mut d, class_off + 32 * k, k % n.max(1));
    }
    d.resize(d.len().next_multiple_of(4), 0);
    (d, class_off)
}

/// An x86-64 PE image (one section without code, its addresses its file offsets) of `infos`
/// functions, each with an unwind record naming a C++ `FuncInfo` of its own, whose IP-to-state
/// maps are all one map of `entries` entries.
fn pe(infos: usize, entries: usize) -> Vec<u8> {
    let mut d = vec![0u8; 0x400];
    d[..2].copy_from_slice(b"MZ");
    d[0x3c] = 0x40;
    d[0x40..0x46].copy_from_slice(b"PE\0\0\x64\x86");
    d[0x46] = 1;
    d[0x54] = 0xf0;
    d[0x58..0x5a].copy_from_slice(&0x20bu16.to_le_bytes());
    d[0x58 + 108] = 16;
    let map = d.len();
    for k in 0..entries {
        d.extend_from_slice(&(0x1000 + 4 * k as u32).to_le_bytes());
        d.extend_from_slice(&(k as u32).to_le_bytes());
    }
    let first = d.len();
    for _ in 0..infos {
        let record = d.len();
        d.extend_from_slice(&[9, 0, 0, 0, 0, 0x20, 0, 0]);
        d.extend_from_slice(&((record + 12) as u32).to_le_bytes());
        for v in [0x1993_0522, 0, 0, 0, 0, entries, map, 0, 0, 0] {
            d.extend_from_slice(&(v as u32).to_le_bytes());
        }
    }
    let pdata = d.len();
    for k in 0..infos {
        for v in [0x1000 + 16 * k, 0x1008 + 16 * k, first + 52 * k] {
            d.extend_from_slice(&(v as u32).to_le_bytes());
        }
    }
    put(&mut d, 0x58 + 136, pdata);
    put(&mut d, 0x58 + 140, 12 * infos);
    d.extend_from_slice(&[0; 64]);
    let size = d.len() - 0x400;
    for (k, v) in [size, 0x400, size, 0x400].into_iter().enumerate() {
        put(&mut d, 0x148 + 8 + 4 * k, v);
    }
    d
}

/// The shapes [`shape`] makes.
const KINDS: u8 = 11;

/// A pair of one of the shapes at about `size` bytes, `a` and `b` its two free parameters.
fn shape(kind: u8, size: usize, a: usize, b: usize) -> (Vec<u8>, Vec<u8>) {
    match kind % KINDS {
        // Base classes sharing one class data item of many methods, new ones each their own.
        0 => {
            let classes = (size / (64 + a % 64)).clamp(2, 60_000);
            let m = (size / 3).clamp(1, 1 << 20);
            let (mut base, class_off) = dex(40, classes);
            let (mut new, new_off) = dex(40, classes);
            let shared = base.len();
            base.extend_from_slice(&[0, 0]);
            uleb(&mut base, m);
            base.push(0);
            for _ in 0..m {
                base.extend_from_slice(&[0, 1, 0x70]);
            }
            for c in 0..classes {
                put(&mut base, class_off + 32 * c + 24, shared);
                let own = new.len();
                new.extend_from_slice(&[0, 0, 1, 0, 0, 1, 0x70]);
                put(&mut new, new_off + 32 * c + 24, own);
            }
            (base, new)
        }
        // String IDs repeating one long string's offset.
        1 => {
            let len = 64 + b % 4096;
            let ids = (size / 4).clamp(1, 60_000);
            let (mut d, _) = dex(40 + ids, 1);
            let long = d.len();
            d.extend_from_slice(&[0x80, 1]);
            d.extend(std::iter::repeat_n(b'x', len));
            d.push(0);
            for i in 40..40 + ids {
                put(&mut d, 0x70 + 4 * i, long);
            }
            let mut new = d.clone();
            new.extend_from_slice(&[0; 4]);
            (d, new)
        }
        // The new file's protos naming overlapping type lists of one count.
        2 => {
            let (base, _) = dex(40, 1);
            let (mut new, _) = dex(40, 1);
            let protos = (size / 12).clamp(1, 20_000);
            let table = new.len();
            new.resize(table + 12 * protos, 0);
            put(&mut new, 0x48, protos);
            put(&mut new, 0x4c, table);
            let run = new.len();
            let count = (a % 4096).max(1);
            new.resize(run + 4 * protos + 4 + 2 * count, 0);
            for at in (run..new.len() - 3).step_by(4) {
                put(&mut new, at, count);
            }
            for i in 0..protos {
                put(&mut new, table + 12 * i + 8, run + 4 * i);
            }
            (base, new)
        }
        // Gzip headers each with a stored block holding the next header, the last cut short or
        // followed by a run of zeros a fixed-Huffman block makes.
        3 => {
            let pad = a % 64;
            let mut unit = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0, 0];
            let len = 10 + pad;
            unit.extend_from_slice(&(len as u16).to_le_bytes());
            unit.extend_from_slice(&(!(len as u16)).to_le_bytes());
            unit.extend(std::iter::repeat_n(b'a', pad));
            let mut base = unit.repeat((size / unit.len()).max(1));
            if b % 2 == 1 {
                base.extend_from_slice(&[0x63, 0x18, 0x05, 0x23, 0x18, 0xff]);
            }
            let mut new = base.clone();
            new.extend_from_slice(b"end");
            (base, new)
        }
        // Gzip headers naming a file whose NUL comes only at the end, if at all.
        4 => {
            let mut base = [0x1f, 0x8b, 8, if a % 2 == 0 { 8 } else { 16 }].repeat((size / 4).max(1));
            if b % 2 == 0 {
                base.extend_from_slice(b"name\0\x03\0");
            }
            let mut new = base.clone();
            new.extend_from_slice(b"more");
            (base, new)
        }
        // An AArch64 ELF whose program headers (of 0 bytes: one, named 65,535 times) all name
        // its code.
        5 => {
            let words = (size / 4).max(16);
            let mut d = vec![0u8; 0x40];
            d[..6].copy_from_slice(b"\x7fELF\x02\x01");
            d[0x12] = 183;
            d[0x20..0x28].copy_from_slice(&0x40u64.to_le_bytes());
            d[0x38..0x3a].copy_from_slice(&((a % 65_535) as u16 + 1).to_le_bytes());
            let mut h = [0u8; 56];
            h[..8].copy_from_slice(&[1, 0, 0, 0, 5, 0, 0, 0]);
            h[32..40].copy_from_slice(&(1u64 << 40).to_le_bytes());
            d.extend_from_slice(&h);
            for k in 0..words {
                d.extend_from_slice(&(if k % 2 == 0 { 0x9400_0000u32 | k as u32 } else { 0x9000_0000 | (k as u32 % 4096) << 5 }).to_le_bytes());
            }
            let mut new = d.clone();
            for k in (0x80..new.len()).step_by(4096) {
                new[k] ^= 1;
            }
            (d, new)
        }
        // zstd frames each with a raw block holding the next frame's header, whose next block it
        // is, the last cut short (C25).
        7 => {
            let unit = [0x28, 0xb5, 0x2f, 0xfd, 0, 0, 6 << 3, 0, 0];
            let base = unit.repeat((size / unit.len()).max(1));
            let mut new = base.clone();
            new.extend_from_slice(&[a as u8, b as u8]);
            (base, new)
        }
        // Text of distinct words with the same first and last eight bytes and length (C25).
        8 => {
            let words = |step: usize| {
                let mut text = Vec::new();
                for k in 0..size / 21 {
                    let m = (k * step) % (size / 42).max(1);
                    text.extend_from_slice(b"aaaaaaaa");
                    text.extend([m / 17_576, m / 676 % 26, m / 26 % 26, m % 26].map(|d| b'a' + d as u8));
                    text.extend_from_slice(b"zzzzzzzz ");
                }
                text
            };
            (words(1 + a % 7), words(1 + b % 5))
        }
        // An x86-64 ELF whose program headers (of 0 bytes: one, named up to 65,535 times) all name
        // its code, the new file its code relinked in shuffled blocks: an approximate copy each (C26).
        9 => {
            let len = size.max(1024);
            let mut x = 0x2545_f491_4f6c_dd1du64 ^ a as u64;
            let mut d: Vec<u8> = (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    if x % 3 == 0 { [0xe8, 0xe9, 0x0f, 0x85, 0x8d, 0x05][(x >> 8) as usize % 6] } else { (x >> 16) as u8 % 8 }
                })
                .collect();
            d[..120].fill(0);
            d[..6].copy_from_slice(b"\x7fELF\x02\x01");
            d[0x12] = 62;
            d[0x20..0x28].copy_from_slice(&0x40u64.to_le_bytes());
            d[0x38..0x3a].copy_from_slice(&((len / 16).min(65_535) as u16).to_le_bytes());
            d[0x40..0x48].copy_from_slice(&[1, 0, 0, 0, 5, 0, 0, 0]);
            d[0x60..0x68].copy_from_slice(&(len as u64).to_le_bytes());
            let block = 32 + a % 96;
            let blocks = (len - 128) / block;
            let mut new = Vec::with_capacity(len);
            for k in 0..blocks {
                let at = 128 + (k * 7919 + b) % blocks * block;
                new.extend_from_slice(&d[at..at + block]);
                let last = new.len() - 1;
                new[last - block / 2] ^= 1;
            }
            (d, new)
        }
        // Text of distinct words of eight letters whose slots in the words table all lie in its
        // first 1/1024 (a short word's key is its bytes; C26).
        10 => {
            let words = |seed: u64| {
                let mut x = 0x2545_f491_4f6c_dd1du64 ^ seed;
                let mut text = Vec::new();
                while text.len() < size {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    let word: [u8; 8] = std::array::from_fn(|i| b'a' + ((x >> (5 * i)) % 26) as u8);
                    if u64::from_le_bytes(word).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 54 == 0 {
                        text.extend_from_slice(&word);
                        text.push(b' ');
                    }
                }
                text
            };
            (words(a as u64), words(a as u64 ^ (b as u64) << 16 | 1))
        }
        // A PE image whose `FuncInfo`s all name one IP-to-state map (C25).
        _ => {
            let infos = (size / (64 + a % 256)).clamp(64, 20_000);
            let base = pe(infos, (size / 16).max(1));
            let mut new = base.clone();
            new[0x400 + b % (size / 16).max(1) * 8] ^= 1;
            (base, new)
        }
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&mode, rest)) = data.split_first() else { return };
    let Some(mut counter) = counter::Counter::new() else { return };
    let num = |k: usize| rest.get(k).map_or(0, |&b| usize::from(b));
    let size = (num(0) << 10 | num(1) << 2).clamp(8 << 10, 256 << 10);
    let (a, b) = (num(2) << 8 | num(3), num(4) << 8 | num(5));
    let level = [1, 3, 5][usize::from(mode >> 3 & 3) % 3];
    let options = ndelta::Options::level(level).threads(1);
    // A container delta of one zlib stream against the base: the base's streams are scanned first.
    let crafted = [0x40, 8, 100, 1, 0, 3, 1, 2, b'x', 0x04, 0x6a];
    let mut container = crafted[..8].to_vec();
    container.extend(ndelta::encode_with(&b""[..], &crafted[8..], ndelta::Options::level(1).check(false)));
    let mut work = |size: usize| {
        let (base, new) = shape(mode, size, a, b);
        let (delta, enc) = counter.count(|| ndelta::encode_with(&base[..], &new, options));
        let (out, dec) = counter.count(|| ndelta::decode_with(&base[..], &delta, ndelta::DecodeOptions::new().threads(1)));
        assert!(out.as_deref() == Ok(&new[..]), "own delta must decode");
        let (_, scan) = counter.count(|| ndelta::decode_with(&base[..], &container, ndelta::DecodeOptions::new().threads(1)));
        [enc, dec, scan]
    };
    // Superlinear where it grows past it at two steps (s/64 to s/8 and s/8 to s): a coder that
    // switches between two ways of coding a shape (an L3 encode of DEX class data costs 263 or 947
    // instructions a byte by its size) passes it once, not twice.
    let (tiny, small, large) = (work(size / 64), work(size / 8), work(size));
    for (k, what) in ["encode", "decode", "container scan"].into_iter().enumerate() {
        let grows = |a: u64, b: u64| b > 24 * a + ALLOWANCE;
        assert!(!(grows(tiny[k], small[k]) && grows(small[k], large[k])), "{what} (kind {}, level {level}): {} instructions at {} bytes, {} at {}, {} at {size}", mode % KINDS, tiny[k], size / 64, small[k], size / 8, large[k]);
    }
});
