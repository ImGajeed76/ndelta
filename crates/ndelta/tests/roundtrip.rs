//! Randomized roundtrip and corruption tests.

#![allow(clippy::unwrap_used)]

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    #[allow(clippy::cast_possible_truncation)]
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

const WORDS: &[&str] = &[
    "fn", "let", "mut", "self", "value", "return", "match", "Some", "None", " ", "  ", "\n", "{",
    "}", "(", ")", ";", "impl", "struct", "pub", "the", "a", "of", "delta", "base", "=", "->", "0",
    "42",
];

fn text(rng: &mut Rng, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 16);
    while out.len() < len {
        out.extend_from_slice(WORDS[rng.below(WORDS.len())].as_bytes());
    }
    out.truncate(len);
    out
}

fn bytes(rng: &mut Rng, len: usize) -> Vec<u8> {
    #[allow(clippy::cast_possible_truncation)]
    (0..len).map(|_| rng.next() as u8).collect()
}

fn mutate(rng: &mut Rng, base: &[u8], edits: usize) -> Vec<u8> {
    let mut out = base.to_vec();
    for _ in 0..edits {
        let at = rng.below(out.len() + 1);
        match rng.below(6) {
            0 => {
                let n = rng.below(40);
                let ins = text(rng, n);
                out.splice(at..at, ins);
            }
            1 => {
                let end = (at + rng.below(60)).min(out.len());
                out.drain(at..end);
            }
            2 if !out.is_empty() => {
                let i = at.min(out.len() - 1);
                #[allow(clippy::cast_possible_truncation)]
                {
                    out[i] = rng.next() as u8;
                }
            }
            3 => {
                let from = rng.below(base.len() + 1);
                let end = (from + rng.below(300)).min(base.len());
                out.splice(at..at, base[from..end].iter().copied());
            }
            4 if at > 0 => {
                let from = rng.below(at);
                let end = (from + rng.below(200)).min(at);
                let chunk = out[from..end].to_vec();
                out.splice(at..at, chunk);
            }
            _ => {
                let n = rng.below(16);
                let ins = bytes(rng, n);
                out.splice(at..at, ins);
            }
        }
    }
    out
}

fn check(base: &[u8], new: &[u8]) {
    let delta = ndelta::encode(base, new);
    let back = ndelta::decode(base, &delta).unwrap();
    assert!(
        back == new,
        "roundtrip failed: base {} new {}",
        base.len(),
        new.len()
    );
}

#[test]
fn empty_inputs() {
    check(b"", b"");
    check(b"abc", b"");
    check(b"", b"abc");
    check(b"a", b"a");
}

#[test]
fn identical_and_tiny() {
    let mut rng = Rng(1);
    for len in 0..64 {
        let base = text(&mut rng, len);
        check(&base, &base);
        let new = mutate(&mut rng, &base, 1);
        check(&base, &new);
    }
}

#[test]
fn random_text_edits() {
    let mut rng = Rng(0x00de_17a5);
    for round in 0..300 {
        let len = [100, 1000, 5000, 20000][round % 4];
        let base = text(&mut rng, len);
        let edits = 1 + rng.below(30);
        let new = mutate(&mut rng, &base, edits);
        check(&base, &new);
    }
}

#[test]
fn random_binary_edits() {
    let mut rng = Rng(77);
    for _ in 0..100 {
        let len = rng.below(10000);
        let base = bytes(&mut rng, len);
        let edits = rng.below(20);
        let new = mutate(&mut rng, &base, edits);
        check(&base, &new);
    }
}

#[test]
fn unrelated_and_repetitive() {
    let mut rng = Rng(5);
    let base = text(&mut rng, 30000);
    let new = text(&mut rng, 30000);
    check(&base, &new);
    check(&base, &vec![b'x'; 70000]);
    check(&vec![0; 1000], &vec![0; 100_000]);
    let mut runs = Vec::new();
    for i in 0..5000u32 {
        runs.extend_from_slice(&i.to_le_bytes());
    }
    check(&runs[..1000], &runs);
}

#[test]
fn garbage_never_panics() {
    let mut rng = Rng(9);
    let base = text(&mut rng, 2000);
    let new = mutate(&mut rng, &base, 10);
    let delta = ndelta::encode(&base, &new);
    for _ in 0..2000 {
        let mut bad = delta.clone();
        let n = 1 + rng.below(3);
        for _ in 0..n {
            let i = rng.below(bad.len());
            #[allow(clippy::cast_possible_truncation)]
            {
                bad[i] ^= 1 << rng.below(8);
            }
        }
        let _ = ndelta::decode(&base, &bad);
        let cut = rng.below(delta.len());
        assert!(ndelta::decode(&base, &delta[..cut]).is_err(), "truncated at {cut}");
    }
    let junk = bytes(&mut rng, 300);
    let _ = ndelta::decode(&base, &junk);
}

#[test]
fn literal_heavy_substitutions() {
    let mut rng = Rng(31);
    for round in 0..20 {
        let len = 20_000 + rng.below(80_000);
        let base = if round % 2 == 0 {
            bytes(&mut rng, len)
        } else {
            text(&mut rng, len)
        };
        let mut new = base.clone();
        let edits = 50 + rng.below(400);
        for _ in 0..edits {
            let at = rng.below(new.len().saturating_sub(64));
            let n = 1 + rng.below(48);
            for b in &mut new[at..at + n] {
                #[allow(clippy::cast_possible_truncation)]
                {
                    *b = rng.next() as u8;
                }
            }
            if rng.below(4) == 0 {
                let count = rng.below(32);
                let ins = bytes(&mut rng, count);
                new.splice(at..at, ins);
            }
        }
        check(&base, &new);
    }
}

/// Literal-heavy binary data whose bytes follow from the ones two before (operands after
/// opcodes): the levels that mix in the second literal model code it smaller.
#[test]
fn binary_literals_follow_the_byte_two_before() {
    let mut rng = Rng(5);
    let base = bytes(&mut rng, 50_000);
    let mut new = Vec::with_capacity(120_000);
    while new.len() < 120_000 {
        #[allow(clippy::cast_possible_truncation)]
        let op = 0x80 | (rng.below(24) as u8);
        #[allow(clippy::cast_possible_truncation)]
        let arg = rng.next() as u8;
        new.extend_from_slice(&[op, arg, op.wrapping_mul(13) ^ (arg & 1)]);
    }
    let mut sizes = Vec::new();
    for level in 3..=ndelta::Options::MAX_LEVEL {
        let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(level));
        assert_eq!(ndelta::decode(&base, &delta).unwrap(), new, "level {level}");
        sizes.push(delta.len());
    }
    // Levels 3, 4 (= 5) and 5: the mixed literal model of level 5 pays here.
    assert!(sizes[2] < sizes[0] * 97 / 100, "level 5 {} vs level 3 {}", sizes[2], sizes[0]);
    let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(5));
    for _ in 0..500 {
        let mut bad = delta.clone();
        let i = rng.below(bad.len());
        bad[i] ^= 1 << (rng.next() % 8);
        let _ = ndelta::decode(&base, &bad);
        assert!(ndelta::decode(&base, &delta[..rng.below(delta.len())]).is_err());
    }
}

/// Recompiled code: the same instructions with many addresses moved by one offset.
#[test]
fn relocated_addresses_become_small_differences() {
    let mut rng = Rng(77);
    let mut base = bytes(&mut rng, 300_000);
    let mut at = 0;
    let mut fields = Vec::new();
    while at + 4 < base.len() {
        #[allow(clippy::cast_possible_truncation)]
        let address = 0x0040_0000 + at as u32;
        base[at..at + 4].copy_from_slice(&address.to_le_bytes());
        fields.push(at);
        at += 12 + rng.below(20);
    }
    let mut new = base.clone();
    for &f in &fields {
        let moved = u32::from_le_bytes(new[f..f + 4].try_into().unwrap()) + 0x1d0;
        new[f..f + 4].copy_from_slice(&moved.to_le_bytes());
    }
    let inserted = bytes(&mut rng, 500);
    new.splice(1000..1000, inserted);
    for level in 1..=ndelta::Options::MAX_LEVEL {
        let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(level));
        assert_eq!(ndelta::decode(&base, &delta).unwrap(), new, "level {level}");
        if level >= 2 {
            assert!(
                delta.len() < new.len() / 16,
                "level {level}: {}",
                delta.len()
            );
        }
    }
    let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(5));
    for _ in 0..2000 {
        let mut bad = delta.clone();
        let i = rng.below(bad.len());
        bad[i] ^= 1 << (rng.next() % 8);
        let _ = ndelta::decode(&base, &bad);
        let cut = rng.below(delta.len());
        if let Ok(out) = ndelta::decode(&base, &delta[..cut]) {
            assert_eq!(out.len(), new.len(), "truncated at {cut}");
            assert_ne!(out, new, "strict prefix {cut} decoded unchanged");
        }
    }
}

/// Mostly new text whose last window is random bytes: levels 2 and up parse each text window
/// with the new data before it, but the scan that random windows get ignored that start and
/// parsed the data before it too, coding operations past the end (since adc5a2f; found on an
/// xlsx's expanded sheet, whose compressed tail made the last window).
#[test]
fn new_text_ending_in_a_random_window_roundtrips() {
    let words = ["alpha", "beta", "gamma", "delta", "epsilon", "zeta", "theta", "kappa"];
    let text = |rng: &mut Rng, n: usize| -> Vec<u8> {
        let mut out = Vec::with_capacity(n + 32);
        while out.len() < n {
            out.extend_from_slice(words[rng.below(words.len())].as_bytes());
            out.extend_from_slice(format!(" {} ", rng.below(100_000)).as_bytes());
            if rng.below(12) == 0 {
                out.push(b'\n');
            }
        }
        out.truncate(n);
        out
    };
    let mut rng = Rng(131);
    let base = text(&mut rng, 200_000);
    let mut new = text(&mut rng, 4 << 20);
    #[allow(clippy::cast_possible_truncation)]
    new.extend((0..40_000).map(|_| rng.next() as u8));
    for level in [2, 3, 5] {
        let options = ndelta::Options::level(level).threads(4);
        let delta = ndelta::encode_with(&base, &new, options);
        assert!(ndelta::decode(&base, &delta).unwrap() == new, "level {level}: decoded data differs");
    }
}

/// ARM64 code whose new version is mostly new instructions: the binary literal contexts by
/// place in the instruction, seeded from the base's bytes at each place, must decode.
#[test]
fn arm64_new_code_roundtrips() {
    let mut rng = Rng(97);
    let mut header = vec![0u8; 128];
    header[..6].copy_from_slice(b"\x7fELF\x02\x01");
    header[18] = 183;
    let opcodes: [u8; 8] = [0x8b, 0x91, 0xf9, 0xb9, 0x94, 0xaa, 0x52, 0x2a];
    let mut code = |n: usize| -> Vec<u8> {
        (0..n)
            .flat_map(|_| {
                #[allow(clippy::cast_possible_truncation)]
                let low = rng.next() as u32 & 0x00ff_ffff & 0x00e0_f8ff;
                (low | u32::from(opcodes[rng.below(opcodes.len())]) << 24).to_le_bytes()
            })
            .collect()
    };
    let mut base = header.clone();
    base.extend(code(300_000));
    let mut new = header;
    new.extend_from_slice(&base[128..200_128]);
    new.extend(code(250_000));
    new.extend_from_slice(&base[600_128..]);
    for level in 1..=ndelta::Options::MAX_LEVEL {
        let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(level));
        assert_eq!(ndelta::decode(&base, &delta).unwrap(), new, "level {level}");
        assert!(delta.len() < new.len(), "level {level}: {}", delta.len());
    }
}

/// ARM64 code (an ELF header for the machine, then instruction words) where a block is
/// inserted: branches across it change their immediate fields by the block's size in words.
#[test]
fn arm64_branches_across_an_insertion() {
    const WORDS_N: usize = 60_000;
    const FUNCTION: usize = 64;
    const INSERTED: usize = 1024;
    const AT: usize = 20_000;
    let mut rng = Rng(83);
    // An ELF header for AArch64 and one executable loadable segment over the whole file.
    let mut header = vec![0u8; 128];
    header[..6].copy_from_slice(b"\x7fELF\x02\x01");
    header[18] = 183;
    header[0x20] = 64;
    header[0x36] = 56;
    header[0x38] = 1;
    header[64] = 1;
    header[68] = 5;
    header[96..104].copy_from_slice(&u64::MAX.to_le_bytes()[..8]);
    let other: Vec<u32> = (0..WORDS_N)
        .map(|_| {
            #[allow(clippy::cast_possible_truncation)]
            let w = rng.next() as u32;
            // Data-processing words: never a branch or an ADRP.
            (w & 0x00ff_ffff) | 0x8b00_0000
        })
        .collect();
    let targets: Vec<usize> = (0..WORDS_N)
        .map(|_| rng.below(WORDS_N / FUNCTION) * FUNCTION)
        .collect();
    let fill: Vec<u32> = (0..INSERTED)
        .map(|_| {
            #[allow(clippy::cast_possible_truncation)]
            let w = rng.next() as u32;
            0x8b00_0000 | (w & 0x00ff_ffff)
        })
        .collect();
    let layout = |moved: bool| {
        let place = |i: usize| if moved && i >= AT { i + INSERTED } else { i };
        let mut words = vec![0u32; WORDS_N + if moved { INSERTED } else { 0 }];
        for i in 0..WORDS_N {
            words[place(i)] = if i % 5 == 0 {
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_possible_wrap,
                    clippy::cast_sign_loss
                )]
                let imm = (place(targets[i]) as i64 - place(i) as i64) as u32 & 0x03ff_ffff;
                0x9400_0000 | imm
            } else {
                other[i]
            };
        }
        if moved {
            words[AT..AT + INSERTED].copy_from_slice(&fill);
        }
        let mut out = header.clone();
        out.extend(words.iter().flat_map(|w| w.to_le_bytes()));
        out
    };
    let (base, new) = (layout(false), layout(true));
    for level in 1..=ndelta::Options::MAX_LEVEL {
        let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(level));
        assert_eq!(ndelta::decode(&base, &delta).unwrap(), new, "level {level}");
        assert!(delta.len() < 4 * INSERTED + 16_000, "level {level}: {}", delta.len());
    }
    for level in [3, 5] {
        let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(level));
        for _ in 0..500 {
            let mut bad = delta.clone();
            let i = rng.below(bad.len());
            bad[i] ^= 1 << (rng.next() % 8);
            let _ = ndelta::decode(&base, &bad);
            assert!(ndelta::decode(&base, &delta[..rng.below(delta.len())]).is_err());
        }
    }
    let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(3));
    for _ in 0..1000 {
        let mut bad = delta.clone();
        let i = rng.below(bad.len());
        bad[i] ^= 1 << (rng.next() % 8);
        let _ = ndelta::decode(&base, &bad);
        assert!(ndelta::decode(&base, &delta[..rng.below(delta.len())]).is_err());
    }
}

/// An x86-64 Windows image whose exception table (`.pdata`) lists functions that moved
/// after one was inserted: the filter layer rewrites the table so that they read the same.
#[test]
fn pe_exception_table_after_an_insertion() {
    const ENTRIES: u32 = 4000;
    const RAW: usize = 0x400;
    let image = |inserted: bool| {
        let mut data = vec![0u8; RAW];
        data[..2].copy_from_slice(b"MZ");
        data[0x3c] = 0x40;
        data[0x40..0x44].copy_from_slice(b"PE\0\0");
        data[0x44..0x46].copy_from_slice(&0x8664u16.to_le_bytes());
        data[0x46] = 1;
        data[0x54] = 0xf0;
        data[0x58..0x5a].copy_from_slice(&0x20bu16.to_le_bytes());
        data[0x58 + 108] = 16;
        let entries = ENTRIES + u32::from(inserted);
        data[0x58 + 136..0x58 + 140].copy_from_slice(&0x1000u32.to_le_bytes());
        data[0x58 + 140..0x58 + 144].copy_from_slice(&(entries * 12).to_le_bytes());
        let section = 0x58 + 0xf0;
        let size = entries * 12;
        for (k, v) in [size, 0x1000, size, 0x400].iter().enumerate() {
            data[section + 8 + 4 * k..section + 12 + 4 * k].copy_from_slice(&v.to_le_bytes());
        }
        let (mut start, mut unwind) = (0x2000u32, 0x9000u32);
        for k in 0..ENTRIES {
            if inserted && k == ENTRIES / 3 {
                data.extend([start, start + 0x55, unwind].iter().flat_map(|v| v.to_le_bytes()));
                start += 0x60;
                unwind += 8;
            }
            let len = 0x20 + (k * 37) % 0x200;
            data.extend([start, start + len, unwind].iter().flat_map(|v| v.to_le_bytes()));
            start += len + 0x10 - len % 0x10;
            unwind += 8 + 4 * (k % 3);
        }
        data
    };
    let (base, new) = (image(false), image(true));
    for level in 1..=ndelta::Options::MAX_LEVEL {
        let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(level));
        assert_eq!(ndelta::decode(&base, &delta).unwrap(), new, "level {level}");
        assert!(delta.len() < 4000, "level {level}: {}", delta.len());
    }
    let mut rng = Rng(91);
    let delta = ndelta::encode(&base, &new);
    for _ in 0..1000 {
        let mut bad = delta.clone();
        let i = rng.below(bad.len());
        bad[i] ^= 1 << (rng.next() % 8);
        let _ = ndelta::decode(&base, &bad);
        assert!(ndelta::decode(&base, &delta[..rng.below(delta.len())]).is_err());
    }
}

/// A small DEX file: `strings` sorted names, a type per name, one proto, a field and a
/// method per type, one class whose methods run code referencing them all.
#[cfg(feature = "jvm")]
fn dex(strings: &[String], seed: u64) -> Vec<u8> {
    let n = strings.len();
    let mut rng = Rng(seed);
    let (str_off, type_off) = (0x70, 0x70 + 4 * n);
    let proto_off = type_off + 4 * n;
    let field_off = proto_off + 12;
    let method_off = field_off + 8 * n;
    let class_off = method_off + 8 * n;
    let data_off = class_off + 32;
    let mut d = vec![0u8; data_off];
    d[..8].copy_from_slice(b"dex\n035\0");
    #[allow(clippy::cast_possible_truncation)]
    let put = |d: &mut Vec<u8>, at: usize, v: usize| {
        d[at..at + 4].copy_from_slice(&(v as u32).to_le_bytes());
    };
    let tables = [
        (n, str_off),
        (n, type_off),
        (1, proto_off),
        (n, field_off),
        (n, method_off),
        (1, class_off),
    ];
    for (k, (count, off)) in tables.into_iter().enumerate() {
        put(&mut d, 0x38 + 8 * k, count);
        put(&mut d, 0x3c + 8 * k, off);
    }
    for (i, name) in strings.iter().enumerate() {
        let at = d.len();
        put(&mut d, str_off + 4 * i, at);
        #[allow(clippy::cast_possible_truncation)]
        d.push(name.len() as u8);
        d.extend_from_slice(name.as_bytes());
        d.push(0);
        put(&mut d, type_off + 4 * i, i);
        #[allow(clippy::cast_possible_truncation)]
        let i16 = (i as u16).to_le_bytes();
        d[field_off + 8 * i..field_off + 8 * i + 2].copy_from_slice(&i16);
        d[field_off + 8 * i + 2..field_off + 8 * i + 4].copy_from_slice(&i16);
        put(&mut d, field_off + 8 * i + 4, i);
        d[method_off + 8 * i..method_off + 8 * i + 2].copy_from_slice(&i16);
        put(&mut d, method_off + 8 * i + 4, i);
    }
    while !d.len().is_multiple_of(4) {
        d.push(0);
    }
    // Code: per method, a few instructions referencing strings, types, fields and methods.
    let mut codes = Vec::new();
    for _ in 0..n {
        let at = d.len();
        let mut insns: Vec<u16> = Vec::new();
        for _ in 0..12 {
            #[allow(clippy::cast_possible_truncation)]
            let target = rng.below(n) as u16;
            match rng.below(4) {
                0 => insns.extend([0x001a, target]),
                1 => insns.extend([0x0022, target]),
                2 => insns.extend([0x0152, target]),
                _ => insns.extend([0x106e, target, 0]),
            }
        }
        insns.push(0x000e);
        d.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        #[allow(clippy::cast_possible_truncation)]
        d.extend_from_slice(&(insns.len() as u32).to_le_bytes());
        d.extend(insns.iter().flat_map(|u| u.to_le_bytes()));
        while !d.len().is_multiple_of(4) {
            d.push(0);
        }
        codes.push(at);
    }
    let class_data = d.len();
    put(&mut d, class_off + 24, class_data);
    let uleb = |d: &mut Vec<u8>, mut v: usize| loop {
        #[allow(clippy::cast_possible_truncation)]
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            d.push(b);
            break;
        }
        d.push(b | 0x80);
    };
    for v in [0, 0, n, 0] {
        uleb(&mut d, v);
    }
    for (i, &code) in codes.iter().enumerate() {
        uleb(&mut d, usize::from(i > 0));
        uleb(&mut d, 1);
        uleb(&mut d, code);
    }
    d
}

/// DEX files where new names were inserted into the sorted tables: every later index
/// shifts, in the code and in the tables, and the maps of the filter layer undo that.
#[cfg(feature = "jvm")]
#[test]
fn dex_indices_shift_after_insertions() {
    let names: Vec<String> = (0..600).map(|i| format!("name{i:05}")).collect();
    let mut more = names.clone();
    for k in [3, 150, 151, 420] {
        more.push(format!("name{k:05}x"));
    }
    more.sort();
    let base = dex(&names, 7);
    let new = dex(&more, 7);
    for level in 1..=ndelta::Options::MAX_LEVEL {
        let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(level));
        assert_eq!(ndelta::decode(&base, &delta).unwrap(), new, "level {level}");
    }
    let delta = ndelta::encode(&base, &new);
    assert_eq!(delta[0], 0x20, "the filter layer");
    let mut rng = Rng(5);
    for _ in 0..1000 {
        let mut bad = delta.clone();
        let i = rng.below(bad.len());
        bad[i] ^= 1 << (rng.next() % 8);
        let _ = ndelta::decode(&base, &bad);
        assert!(ndelta::decode(&base, &delta[..rng.below(delta.len())]).is_err());
    }
}

/// Index maps: an entry without a counterpart, then entries whose shift (zigzagged
/// `u64::MAX - 1`) overflows when added to their index. Decoding must refuse them, not
/// overflow (decode fuzzer).
#[cfg(feature = "jvm")]
const OVERFLOWING_MAPS: [u8; 14] = [2, 1, 0, 1, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1];

/// A DEX filter delta with [`OVERFLOWING_MAPS`] is refused.
#[cfg(feature = "jvm")]
#[test]
fn dex_map_shifts_out_of_range_are_errors() {
    let names: Vec<String> = (0..40).map(|i| format!("name{i:05}")).collect();
    let base = dex(&names, 7);
    let mut delta = vec![0x20, 3, 14];
    delta.extend_from_slice(&OVERFLOWING_MAPS);
    delta.extend_from_slice(&ndelta::encode(&base, &base));
    assert!(ndelta::decode(&base, &delta).is_err());
}

/// A deflated zip entry (local header and data).
#[cfg(feature = "corrections")]
#[allow(clippy::cast_possible_truncation)]
fn zip_entry(name: &str, plain: &[u8]) -> Vec<u8> {
    let data = miniz_oxide::deflate::compress_to_vec(plain, 6);
    let mut out = b"PK\x03\x04".to_vec();
    out.extend_from_slice(&[20, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&(plain.len() as u32).to_le_bytes());
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(&data);
    out
}

/// Zip archives (APKs) of two DEX files that swapped places, with names inserted into both.
#[cfg(all(feature = "corrections", feature = "jvm"))]
fn dex_apks() -> (Vec<u8>, Vec<u8>) {
    let names: Vec<String> = (0..700).map(|i| format!("name{i:05}")).collect();
    let others: Vec<String> = (0..300).map(|i| format!("other{i:04}")).collect();
    let insert = |list: &[String], at: &[usize]| {
        let mut more = list.to_vec();
        more.extend(at.iter().map(|&k| format!("{}x", list[k])));
        more.sort();
        more
    };
    let base = [
        zip_entry("classes.dex", &dex(&names, 7)),
        zip_entry("classes2.dex", &dex(&others, 8)),
    ]
    .concat();
    let new = [
        zip_entry("classes.dex", &dex(&insert(&others, &[5, 200]), 8)),
        zip_entry("classes2.dex", &dex(&insert(&names, &[3, 150, 420]), 7)),
        b"tail".to_vec(),
    ]
    .concat();
    (base, new)
}

/// [`dex_apks`]: the container layer pairs the DEX files by size and remaps the base's (filter
/// 5). Levels 4 and 5 keep the smaller delta; level 3 weighs the container's slower decoding,
/// which these few kilobytes do not pay for.
#[cfg(all(feature = "corrections", feature = "jvm"))]
#[test]
fn dex_files_in_zip_archives_are_remapped() {
    let (base, new) = dex_apks();
    // The fastest level leaves archives compressed.
    let quick = ndelta::encode_with(&base, &new, ndelta::Options::level(1));
    assert!(quick[0] & 3 != 0, "a core delta");
    assert_eq!(ndelta::decode(&base, &quick).unwrap(), new);
    let default = ndelta::encode(&base, &new);
    assert_eq!(ndelta::decode(&base, &default).unwrap(), new);
    for level in [4, 5] {
        let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(level));
        assert_eq!(&delta[..2], &[0x20, 5], "level {level}: DEX maps in a container");
        assert_eq!(ndelta::decode(&base, &delta).unwrap(), new, "level {level}");
        assert_eq!(ndelta::decoded_len(base.len(), &delta), Ok(new.len()));
        let unmapped = ndelta::encode_with(
            &base,
            &new,
            ndelta::Options::level(level).containers(false),
        );
        assert!(delta.len() < unmapped.len(), "level {level}");
    }
    let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(5));
    let mut rng = Rng(6);
    for _ in 0..300 {
        let mut bad = delta.clone();
        let i = rng.below(bad.len());
        bad[i] ^= 1 << (rng.next() % 8);
        let _ = ndelta::decode(&base, &bad);
        let _ = ndelta::decoded_len(base.len(), &bad);
        assert!(ndelta::decode(&base, &delta[..rng.below(delta.len())]).is_err());
    }
}

/// Filter 5's retired map kinds 0 and 2 (DEX maps without an offset map) are refused as an
/// unsupported version. The delta: identity maps of the base's first DEX file in front of a
/// container delta made without maps, which decoders before the retirement rebuilt the new data
/// from under all three DEX kinds.
#[cfg(all(feature = "corrections", feature = "jvm"))]
#[test]
fn retired_dex_map_kinds_are_refused() {
    let (base, new) = dex_apks();
    let inner = ndelta::encode_with(&base, &new, ndelta::Options::level(5).jvm(false));
    assert_eq!(inner[0], 0x40, "a container delta");
    let names: Vec<String> = (0..700).map(|i| format!("name{i:05}")).collect();
    let first = dex(&names, 7);
    // Per ID table (sizes in the header): one run of shift 0 (zigzagged plus one), or none.
    let mut ids = Vec::new();
    for k in 0..5 {
        let count = u32::from_le_bytes(first[0x38 + 8 * k..0x3c + 8 * k].try_into().unwrap());
        assert!(count < 0x4000);
        if count == 0 {
            ids.push(0);
        } else {
            // The count as a varint in its shortest form.
            ids.push(1);
            if count >= 0x80 {
                ids.push(u8::try_from(count & 0x7f).unwrap() | 0x80);
            }
            ids.extend_from_slice(&[u8::try_from(if count >= 0x80 { count >> 7 } else { count }).unwrap(), 1]);
        }
    }
    // Filter 5 remapping stream 0: its kind, then the maps' length and bytes.
    let filtered = |kind: u8, maps: &[u8]| {
        let mut delta = vec![0x20, 5, 1, 0, kind, u8::try_from(maps.len()).unwrap()];
        delta.extend_from_slice(maps);
        delta.extend_from_slice(&inner);
        delta
    };
    // With an empty offset map after them, the same maps are kind 3's.
    let with_offsets = [&ids[..], &[0]].concat();
    assert_eq!(ndelta::decode(&base, &filtered(3, &with_offsets)).unwrap(), new);
    for kind in [0, 2] {
        for maps in [&ids[..], &with_offsets] {
            assert_eq!(ndelta::decode(&base, &filtered(kind, maps)), Err(ndelta::Error::UnsupportedVersion), "kind {kind}");
        }
    }
}

/// Text of `len` bytes, the same for the same seed.
fn lines(seed: u32, len: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut k = 0;
    while out.len() < len {
        out.extend_from_slice(format!("line {k} of text {seed}, with some words to copy\n").as_bytes());
        k += 1;
    }
    out.truncate(len);
    out
}

/// Deltas carry no check value by default; asked for one ([`ndelta::Options::check`]), every
/// delta is a checked delta, whatever the size: `0xB0`, the default delta, then the value.
#[cfg(feature = "std")]
#[test]
fn check_values_only_where_asked() {
    for len in [0, 1, 100, 4095, 4096, 50_000] {
        let base = lines(1, len + 300);
        let mut new = lines(1, len);
        if len > 0 {
            new[len / 2] = b'#';
        }
        for level in 0..=ndelta::Options::MAX_LEVEL {
            let options = ndelta::Options::level(level).threads(1);
            let plain = ndelta::encode_with(&base, &new, options);
            let checked = ndelta::encode_with(&base, &new, options.check(true));
            assert_ne!(plain.first(), Some(&0xb0), "{len} level {level}: no check value by default");
            assert_eq!(checked.len(), plain.len() + 5, "{len} level {level}");
            assert_eq!((checked[0], &checked[1..checked.len() - 4]), (0xb0, &plain[..]), "{len} level {level}");
            for delta in [&plain, &checked] {
                assert_eq!(ndelta::decode(&base, delta).unwrap(), new);
                assert_eq!(ndelta::decoded_len(base.len(), delta), Ok(new.len()));
            }
            let (layers, ..) = ndelta::describe(base.len(), &checked).unwrap();
            assert_eq!(layers[0], "check value");
        }
    }
    let mut chain = ndelta::Chain::new(ndelta::Options::default());
    assert_ne!(chain.push(&lines(2, 9000))[0], 0xb0);
    let mut streamed = Vec::new();
    ndelta::encode_stream(&[], &lines(2, 9000)[..], 9000, &mut streamed, ndelta::Options::default()).unwrap();
    assert_ne!(streamed[0], 0xb0);
}

/// A reader giving at most `chunk` bytes a call, as pipes and sockets may.
#[cfg(feature = "std")]
struct Chunked<'a> {
    data: &'a [u8],
    chunk: usize,
}

#[cfg(feature = "std")]
impl std::io::Read for Chunked<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = buf.len().min(self.chunk).min(self.data.len());
        buf[..n].copy_from_slice(&self.data[..n]);
        self.data = &self.data[n..];
        Ok(n)
    }
}

/// What every decoder entry point makes of `delta` against `base`: `decode`,
/// `Decoder::decode_into`, `decode_stream` and `decode_stream_mut` (reading `chunk` bytes at a
/// time) and `decode_mapped_mut` (the command-line tool's, for files). They must agree.
#[cfg(feature = "std")]
fn decoded_everywhere(base: &[u8], delta: &[u8], chunk: usize) -> Result<Vec<u8>, ndelta::Error> {
    let error = |e: std::io::Error| *e.get_ref().and_then(|e| e.downcast_ref::<ndelta::Error>()).unwrap();
    let options = ndelta::DecodeOptions::default();
    let mut results = vec![ndelta::decode(base, delta)];
    let mut out = Vec::new();
    results.push(ndelta::Decoder::new().decode_into(base, delta, options, &mut out).map(|()| out));
    let mut out = Vec::new();
    results.push(ndelta::decode_stream(base, Chunked { data: delta, chunk }, &mut out, options).map(|_| out).map_err(error));
    let mut out = Vec::new();
    results.push(ndelta::decode_stream_mut(&mut base.to_vec(), Chunked { data: delta, chunk }, &mut out, options).map(|_| out).map_err(error));
    let mut out = Vec::new();
    results.push(ndelta::decode_mapped_mut(&mut base.to_vec(), delta, &mut out, options).map(|_| out).map_err(error));
    for (k, r) in results.iter().enumerate().skip(1) {
        assert!(*r == results[0], "entry point {k}: {:?} where decode gives {:?}", r.as_ref().map(Vec::len), results[0].as_ref().map(Vec::len));
    }
    results.swap_remove(0)
}

/// A segmented delta ends where its last segment does: a byte after it (before the check
/// value of a checked delta, or after a filter's inner delta) is refused as corrupt by every
/// entry point, as the in-memory and the stream decoders once disagreed.
#[cfg(feature = "std")]
#[test]
fn segmented_deltas_end_where_their_segments_do() {
    let mut rng = Rng(0x5e9_e17d);
    let base = bytes(&mut rng, 5 << 20);
    let new = mutate(&mut rng, &base, 300);
    let entries: Vec<(u64, u64)> = (0..3000u64).map(|k| (0x20_0000 + 8 * k, 0x40_0000 + 48 * k)).collect();
    let moved: Vec<(u64, u64)> = entries.iter().map(|&(o, a)| (o + 0x1040, a + 0x230)).collect();
    let (elf, elf_new) = (elf_with_relocations(&entries, &base), elf_with_relocations(&moved, &new));
    for (base, new, check, filtered) in [(&base, &new, false, false), (&base, &new, true, false), (&elf, &elf_new, false, true), (&elf, &elf_new, true, true)] {
        let delta = ndelta::encode_with(base, new, ndelta::Options::level(1).threads(2).check(check));
        let (layers, ..) = ndelta::describe(base.len(), &delta).unwrap();
        assert!(layers.iter().any(|l| l.starts_with("segmented")), "{layers:?}");
        assert_eq!(layers.iter().any(|l| l.starts_with("filter")), filtered, "{layers:?}");
        assert!(decoded_everywhere(base, &delta, 4096).unwrap() == *new, "check {check}, filtered {filtered}: round trip");
        let mut longer = delta.clone();
        longer.insert(delta.len() - if check { 4 } else { 0 }, 0x99);
        for chunk in [1, 5, 4096] {
            let decoded = decoded_everywhere(base, &longer, chunk);
            assert!(decoded == Err(ndelta::Error::Corrupt), "check {check}, filtered {filtered}: {:?}", decoded.map(|d| d.len()));
        }
    }
}

/// A checked delta decoded against a wrong base, damaged or cut is refused, never decoded to
/// wrong data: `Mismatch` where the delta's own structure lets it through (here splices of
/// small and larger data, which any base of the same length takes), the same by every entry
/// point (stream decoders reading 1 to 5 bytes at a time) and by a chain and a history.
#[cfg(feature = "std")]
#[test]
fn checked_deltas_refuse_wrong_data() {
    let base = lines(2, 20_000);
    let mut new = base.clone();
    new[300..304].copy_from_slice(b"####");
    let small = lines(5, 300);
    let mut small_new = small.clone();
    small_new[100] = b'#';
    let mut rng = Rng(0x0c4e_c6ed);
    let binary = bytes(&mut rng, 5 << 20);
    let edited = mutate(&mut rng, &binary, 200);
    for (base, new, options, kind) in [
        (&small, &small_new, ndelta::Options::default(), "splice"),
        (&base, &new, ndelta::Options::default(), "splice"),
        (&base, &lines(4, 20_000), ndelta::Options::level(5), ""),
        (&binary, &edited, ndelta::Options::level(1).threads(2), "segmented"),
    ] {
        let options = options.check(true);
        let delta = ndelta::encode_with(base, new, options);
        let (layers, ..) = ndelta::describe(base.len(), &delta).unwrap();
        assert_eq!(layers[0], "check value");
        assert!(layers.iter().any(|l| l.starts_with(kind)), "{layers:?}");
        assert!(decoded_everywhere(base, &delta, 3).unwrap() == *new, "{kind}: round trip");
        // A base of the same length that differs where the delta copies from it: refused, as
        // a mismatch where nothing else finds it.
        let wrong: Vec<u8> = base.iter().map(|b| b ^ 0x20).collect();
        let refused = decoded_everywhere(&wrong, &delta, 4).unwrap_err();
        if kind == "splice" {
            assert_eq!(refused, ndelta::Error::Mismatch);
        }
        let mut chain = ndelta::Chain::after(&[ndelta::Version::Data(&wrong)], options, ndelta::DecodeOptions::default()).unwrap();
        assert_eq!(chain.read(&delta, ndelta::DecodeOptions::default()), Err(refused));
        let history = [ndelta::Version::Data(&wrong[..]), ndelta::Version::Delta(&delta)];
        assert_eq!(ndelta::decode(&history, &ndelta::encode(new, new)), Err(refused), "a version rebuilt");
        // Bits flipped across the delta: an error, never other data; in the check value a
        // mismatch everywhere.
        let mut flips = 0;
        for i in (0..delta.len()).step_by(delta.len() / 200 + 1) {
            let mut bad = delta.clone();
            bad[i] ^= 1 << (i % 8);
            let decoded = ndelta::decode(base, &bad);
            assert!(decoded.is_err() || decoded.as_ref() == Ok(new), "byte {i}");
            flips += usize::from(decoded == Err(ndelta::Error::Mismatch));
        }
        for (k, i) in (delta.len() - 4..delta.len()).enumerate() {
            let mut bad = delta.clone();
            bad[i] ^= 0x10;
            assert_eq!(decoded_everywhere(base, &bad, k + 1), Err(ndelta::Error::Mismatch), "{kind}: check value byte {i}");
        }
        assert!(flips > 0 || delta.len() < 200, "{kind}");
        // Cut anywhere in or before the check value: an error everywhere.
        for cut in 1..=6 {
            assert!(decoded_everywhere(base, &delta[..delta.len() - cut], cut).is_err(), "{kind}: cut {cut}");
        }
    }
}

/// A checked history delta (a reference, or the history layer) given as the first version of a
/// history needs the versions it names there too, as when decoded on its own: the check value
/// in front does not hide the layer from a history's rebuild.
#[test]
fn checked_history_deltas_need_their_versions_everywhere() {
    use ndelta::Version;
    let v0 = lines(6, 6000);
    let mut v1 = v0.clone();
    v1[10] = b'#';
    let options = ndelta::Options::default().check(true);
    let revert = ndelta::encode_with(&[Version::Data(&v0), Version::Data(&v1)][..], &v0, options).unwrap();
    assert_eq!(revert[..2], [0xb0, 0x04], "a reference two back, checked");
    // The history layer naming the two versions before, with the check value of the data it
    // rebuilds (one version alone has forms of its own).
    let alone = ndelta::encode_with(&b""[..], &v0, options);
    let layered = [&[0xb0, 0x08, 2, 0, 0][..], &alone[1..]].concat();
    let next = ndelta::encode(&v0, &v1);
    for delta in [&revert, &layered] {
        assert!(matches!(ndelta::decode(&[] as &[Version], delta), Err(ndelta::Error::NeedsEarlier(_))));
        let history = [Version::Delta(delta)];
        assert!(matches!(ndelta::decode(&history, &next), Err(ndelta::Error::NeedsEarlier(_))), "{:?}", ndelta::decode(&history, &next).map(|d| d.len()));
        assert!(matches!(ndelta::Chain::after(&history, options, ndelta::DecodeOptions::default()), Err(ndelta::Error::NeedsEarlier(_))));
    }
}

/// A container delta whose PNG stream claims some 2^60 chunk sizes in a few bytes (listed, or
/// all alike), declaring huge new data: refused as corrupt, without the allocation for them that
/// once panicked or aborted (in the check for values kept for later versions, and in the
/// stream's rebuild).
#[cfg(feature = "containers")]
#[test]
fn chunk_counts_a_png_stream_cannot_hold_are_refused() {
    let listed = [0x80u8, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x20, 0x00];
    let uniform = [0x81u8, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x20, 0x00, 0x00];
    for new_len in [u64::MAX, 1 << 60, 1_000_000_000] {
        for body in [&listed[..], &uniform] {
            // Scan flags PNG and zlib; one stream: gap 0, kind 4 (a PNG's, zlib settings), no plain
            // text, the body all its own bytes.
            let varint = |out: &mut Vec<u8>, mut v: u64| {
                while v >= 0x80 {
                    out.push(u8::try_from(v & 0x7f).unwrap() | 0x80);
                    v >>= 7;
                }
                out.push(u8::try_from(v).unwrap());
            };
            let mut delta = vec![0x40, 12];
            for v in [new_len, 1, 0] {
                varint(&mut delta, v);
            }
            delta.push(4);
            for v in [0, body.len() as u64] {
                varint(&mut delta, v);
            }
            delta.extend_from_slice(&ndelta::encode_with(&b""[..], body, ndelta::Options::level(1)));
            // Past the address space (32-bit targets) the declared length is too large.
            let refused = if usize::try_from(new_len).is_ok() { ndelta::Error::Corrupt } else { ndelta::Error::TooLarge };
            assert_eq!(ndelta::decode(&b""[..], &delta), Err(refused), "{new_len}");
            let limited = ndelta::DecodeOptions::default().max_output(1_000_000_000);
            assert!(ndelta::decode_with(&b""[..], &delta, limited).is_err());
        }
    }
}

/// Only a whole delta carries a check value: a checked delta inside a filter or the history
/// layer is corrupt, to `decoded_len`, `describe` and every decoder.
#[cfg(feature = "std")]
#[test]
fn checked_deltas_inside_layers_are_corrupt() {
    let base = lines(7, 5000);
    let mut new = base.clone();
    new[2000..2004].copy_from_slice(b"####");
    let checked = ndelta::encode_with(&base, &new, ndelta::Options::default().check(true));
    assert_eq!(checked[0], 0xb0);
    for layer in [&[0x20u8, 1][..], &[0x08, 1, 0], &[0xb0]] {
        let mut delta = layer.to_vec();
        delta.extend_from_slice(&checked);
        if layer == [0xb0] {
            delta.extend_from_slice(&checked[checked.len() - 4..]);
        }
        assert_eq!(ndelta::decoded_len(base.len(), &delta), Err(ndelta::Error::Corrupt), "{layer:?}");
        assert_eq!(ndelta::describe(base.len(), &delta).map(|d| d.0), Err(ndelta::Error::Corrupt), "{layer:?}");
        let decoded = decoded_everywhere(&base, &delta, 3);
        assert!(decoded == Err(ndelta::Error::Corrupt), "{layer:?}: {:?}", decoded.map(|d| d.len()));
    }
}

/// Values kept for later versions are refused as an unsupported version on every target, also
/// past 2^32 (32-bit targets once called those corrupt): inline model values (128 and up;
/// the pairs the models exclude are corrupt), font layer base values, base64 separators.
#[test]
fn values_kept_for_later_versions_at_any_width() {
    let varint = |out: &mut Vec<u8>, mut v: u64| {
        while v >= 0x80 {
            out.push(u8::try_from(v & 0x7f).unwrap() | 0x80);
            v >>= 7;
        }
        out.push(u8::try_from(v).unwrap());
    };
    let base = lines(8, 3000);
    // A coded delta of the same length, separated layout (1), whose literal header names an inline
    // mode (7) and its model value.
    for (models, refused) in [(128u64, ndelta::Error::UnsupportedVersion), (1 << 32, ndelta::Error::UnsupportedVersion), (4, ndelta::Error::Corrupt)] {
        let mut delta = Vec::new();
        varint(&mut delta, 1 << 2 | 0b10);
        varint(&mut delta, models << 3 | 7);
        delta.extend_from_slice(&[0; 16]);
        assert_eq!(ndelta::decode(&base, &delta), Err(refused), "models {models}");
    }
    #[cfg(feature = "fonts")]
    for value in [6, 1 << 32] {
        let mut delta = vec![0x80, 10];
        varint(&mut delta, value);
        assert_eq!(ndelta::decode(&base, &delta), Err(ndelta::Error::UnsupportedVersion), "font base {value}");
        assert_eq!(ndelta::decoded_len(base.len(), &delta), Err(ndelta::Error::UnsupportedVersion), "font base {value}");
    }
    #[cfg(feature = "base64")]
    for code in [4 << 1, 1 << 33] {
        // New length, one run: gap, plain length, line length, separator code.
        let mut delta = vec![0x70];
        for v in [100, 1, 0, 300, 76, code] {
            varint(&mut delta, v);
        }
        assert_eq!(ndelta::decode(&base, &delta), Err(ndelta::Error::UnsupportedVersion), "separator code {code}");
    }
}

/// A reader interrupted by signals every other call (as a pipe may be), at either phase: the
/// stream decoders retry, also where a checked delta's end is looked for.
#[cfg(feature = "std")]
#[test]
fn stream_decoders_retry_interrupted_reads() {
    struct Interrupted<'a> {
        data: &'a [u8],
        now: bool,
    }
    impl std::io::Read for Interrupted<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.now = !self.now;
            if self.now {
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            let n = buf.len().min(self.data.len()).min(7);
            buf[..n].copy_from_slice(&self.data[..n]);
            self.data = &self.data[n..];
            Ok(n)
        }
    }
    let base = lines(9, 8000);
    let mut new = base.clone();
    new[4000..4004].copy_from_slice(b"####");
    for check in [false, true] {
        let delta = ndelta::encode_with(&base, &new, ndelta::Options::default().check(check));
        for now in [false, true] {
            let mut out = Vec::new();
            ndelta::decode_stream(&base, Interrupted { data: &delta, now }, &mut out, ndelta::DecodeOptions::default()).unwrap();
            assert_eq!(out, new);
            let mut out = Vec::new();
            ndelta::decode_stream_mut(&mut base.clone(), Interrupted { data: &delta, now }, &mut out, ndelta::DecodeOptions::default()).unwrap();
            assert_eq!(out, new);
        }
    }
}

/// A container delta whose stream names a value kept for later versions in its own bytes (a
/// libzstd release, a corrections version, a zlib tool): refused as an unsupported version
/// before any rebuild, end to end.
#[cfg(all(feature = "containers", feature = "corrections", feature = "zstd"))]
#[test]
fn container_streams_naming_later_values_are_unsupported() {
    // Scan flags; one stream (gap 0, the kind, no plain text, the body all its own bytes).
    for (flags, kind, these, later) in [
        (64u8, 9u8, &[3u8, 2][..], true),
        (64, 9, &[3, 1], false),
        (16, 5, &[3, 0, 0], true),
        (8, 3, &[6, 14], true),
        (8, 3, &[6, 7, 2, 0x80, 0x80, 4], true),
    ] {
        let mut delta = vec![0x40, flags, 100, 1, 0, kind, 0, u8::try_from(these.len()).unwrap()];
        delta.extend_from_slice(&ndelta::encode_with(&b""[..], these, ndelta::Options::level(1)));
        let decoded = ndelta::decode(&b""[..], &delta);
        assert_eq!(decoded == Err(ndelta::Error::UnsupportedVersion), later, "kind {kind} {these:?}: {decoded:?}");
    }
}

/// A checked delta has a byte of its own, a delta (a byte at least) and 4 bytes of check
/// value: shorter, it is truncated.
#[test]
fn checked_deltas_under_6_bytes_are_truncated() {
    for len in 1..=5 {
        let mut delta = vec![0xb0];
        delta.resize(len, 0x02);
        assert_eq!(ndelta::decode(&b"base"[..], &delta), Err(ndelta::Error::Truncated), "{len}");
        assert_eq!(ndelta::decoded_len(4, &delta), Err(ndelta::Error::Truncated), "{len}");
    }
}

#[test]
fn output_limit_is_enforced() {
    let base = b"hello world, hello world";
    let new = vec![b'z'; 10_000];
    let delta = ndelta::encode(base, &new);
    assert_eq!(ndelta::decoded_len(base.len(), &delta), Ok(new.len()));
    assert_eq!(
        ndelta::decode_with(base, &delta, ndelta::DecodeOptions::default().max_output(9_999)),
        Err(ndelta::Error::TooLarge)
    );
    assert_eq!(
        ndelta::decode_with(base, &delta, ndelta::DecodeOptions::default().max_output(10_000)).unwrap(),
        new
    );
}

#[test]
fn large_inputs_use_parallel_segments() {
    let mut rng = Rng(4242);
    let base = text(&mut rng, 65 << 20);
    let new = mutate(&mut rng, &base, 300);
    for threads in [1, 4] {
        let options = ndelta::Options::level(1).threads(threads);
        let delta = ndelta::encode_with(&base, &new, options);
        assert!(
            ndelta::decode(&base, &delta).unwrap() == new,
            "threads {threads}"
        );
    }
}

/// Text with a window of changed binary data, parsed in windows on two threads: the
/// binary window's copies follow its diagonal approximately (level 1) or are approximate
/// runs (level 3), and the stream joined from all windows, much smaller than segments since
/// later windows repeat the first, must code them as approximate copies too.
#[test]
fn joined_windows_keep_approximate_copies() {
    let mut rng = Rng(0x0901_2210);
    let window = 2 << 20;
    let first = text(&mut rng, window);
    let binary = bytes(&mut rng, window);
    let mut changed = binary.clone();
    let mut at = rng.below(24);
    while at < window {
        #[allow(clippy::cast_possible_truncation)]
        {
            changed[at] ^= 1 + (rng.next() % 255) as u8;
        }
        at += 12 + rng.below(24);
    }
    let base = [text(&mut rng, window), binary].concat();
    let new = [&first[..], &first, &changed, &first].concat();
    for level in 1..=3 {
        let options = ndelta::Options::level(level).threads(2);
        let delta = ndelta::encode_with(&base, &new, options);
        assert!(
            ndelta::decode(&base, &delta).unwrap() == new,
            "level {level}"
        );
    }
}

#[cfg(feature = "std")]
#[test]
fn streaming_matches_in_memory_decoding() {
    let mut rng = Rng(777);
    for size in [50_000usize, 70 << 20] {
        let base = text(&mut rng, size);
        let new = mutate(&mut rng, &base, 200);
        let mut delta = Vec::new();
        let written = ndelta::encode_stream(
            &base,
            &new[..],
            new.len() as u64,
            &mut delta,
            ndelta::Options::level(1),
        )
        .unwrap();
        assert_eq!(written, delta.len() as u64);
        let mut back = Vec::new();
        ndelta::decode_stream(&base, &delta[..], &mut back, ndelta::DecodeOptions::default()).unwrap();
        assert!(back == new, "stream roundtrip {size}");
        assert!(
            ndelta::decode(&base, &delta).unwrap() == new,
            "in-memory decode of stream {size}"
        );
    }
}

#[cfg(feature = "std")]
#[test]
fn deltas_carry_a_format_version() {
    let base = b"the quick brown fox jumps over the lazy dog".repeat(50);
    let mut new = base.clone();
    new[700..705].copy_from_slice(b"QUICK");
    for level in 1..=ndelta::Options::MAX_LEVEL {
        let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(level));
        assert!(delta[0] & 3 != 0, "level {level}: a core delta");
        let mut future = delta.clone();
        future[0] = 0xd0; // a layer tag no version has yet
        assert_eq!(
            ndelta::decode(&base, &future),
            Err(ndelta::Error::UnsupportedVersion)
        );
        assert_eq!(ndelta::decoded_len(base.len(), &delta), Ok(new.len()));
        let mut out = Vec::new();
        ndelta::decode_stream(&base, &delta[..], &mut out, ndelta::DecodeOptions::default()).unwrap();
        assert_eq!(out, new);
        assert!(ndelta::decode_stream(&base, &future[..], &mut Vec::new(), ndelta::DecodeOptions::default()).is_err());
    }
    let mut streamed = Vec::new();
    ndelta::encode_stream(
        &base,
        &new[..],
        new.len() as u64,
        &mut streamed,
        ndelta::Options::default(),
    )
    .unwrap();
    assert!(streamed[0] & 3 != 0, "a core delta");
}

#[test]
fn small_edits_in_large_bases_find_distant_copies() {
    let mut rng = Rng(0x5eed_1a2e);
    // Random bytes, so only the moved block itself can match it.
    let base = bytes(&mut rng, 300_000);
    // A one-word change: the region around the edit is enough.
    let mut small = base.clone();
    small[150_000..150_004].copy_from_slice(b"WORD");
    // A block copied from far away into the middle: needs the whole base indexed.
    let mut moved = base[..150_000].to_vec();
    moved.extend_from_slice(&base[10_000..14_000]);
    moved.extend_from_slice(&base[150_000..]);
    for level in 1..=6 {
        for new in [&small, &moved] {
            let delta = ndelta::encode_with(&base, new, ndelta::Options::level(level));
            assert_eq!(
                &ndelta::decode(&base, &delta).unwrap(),
                new,
                "level {level}"
            );
        }
        let moved_delta = ndelta::encode_with(&base, &moved, ndelta::Options::level(level));
        assert!(
            moved_delta.len() < 200,
            "level {level}: {} bytes",
            moved_delta.len()
        );
    }
}

#[test]
fn records_changing_in_the_same_places() {
    let mut rng = Rng(0x7a12_0042);
    // An archive-like file: members of random length, each behind a 512-byte header whose
    // timestamp and checksum fields change between versions.
    let mut base = Vec::new();
    let mut new = Vec::new();
    for member in 0..300u32 {
        let mut header = text(&mut rng, 512);
        header.truncate(512);
        let mut changed = header.clone();
        changed[3] ^= 1;
        changed[136..148].copy_from_slice(b"14513352010\0");
        changed[148..156].copy_from_slice(format!("{:06o}\0 ", 10_000 + member).as_bytes());
        let len = 200 + rng.below(3000);
        let body = text(&mut rng, len);
        base.extend_from_slice(&header);
        base.extend_from_slice(&body);
        new.extend_from_slice(&changed);
        new.extend_from_slice(&body);
    }
    for level in 1..=6 {
        let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(level));
        assert_eq!(ndelta::decode(&base, &delta).unwrap(), new, "level {level}");
    }
}

/// A9 audit H-1: [`dex_apks`] and a jar pair decoded under memory limits, bisected to the least
/// one, each decode on a thread of its own with a deadline: a container remaps a base stream with
/// the remap's tables taken inside the hold of the remapped copy (beside it, the take of what the
/// chain may still take waited forever for bytes the same thread held).
#[cfg(all(feature = "corrections", feature = "jvm"))]
#[test]
fn remapped_containers_decode_under_memory_limits() {
    let class = |c: &[u8]| [zip_entry("org/slf4j/spi/DefaultLoggingEventBuilder.class", c), b"tail".to_vec()].concat();
    let jar = (
        class(include_bytes!("data/DefaultLoggingEventBuilder-2.0.12.class")),
        class(include_bytes!("data/DefaultLoggingEventBuilder-2.0.13.class")),
    );
    for (name, (base, new)) in [("apk", dex_apks()), ("jar", jar)] {
        let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(5));
        assert_eq!(&delta[..2], &[0x20, 5], "{name}: maps in a container");
        let (base, delta) = (std::sync::Arc::new(base), std::sync::Arc::new(delta));
        let run = |m: usize| {
            let (tx, rx) = std::sync::mpsc::channel();
            let (b, d) = (base.clone(), delta.clone());
            std::thread::spawn(move || {
                let opts = ndelta::DecodeOptions::default().max_memory(Some(m)).threads(1);
                let _ = tx.send(ndelta::decode_with(&b[..], &d[..], opts));
            });
            rx.recv_timeout(std::time::Duration::from_secs(120)).unwrap_or_else(|_| panic!("{name}: max_memory {m}: no result in 120 s"))
        };
        let (mut lo, mut hi) = (0usize, 1 << 30);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if run(mid).is_ok() { hi = mid } else { lo = mid + 1 }
        }
        eprintln!("A9 H-1 {name}: least max_memory {lo}");
        assert_eq!(run(lo), Ok(new.clone()), "{name}");
        assert_eq!(run(lo - 1), Err(ndelta::Error::TooLarge), "{name}");
    }
}

/// Two versions of a recompiled Java class in jars: the base class's constant pool is remapped
/// into the new numbering (filter 5), and damaged deltas fail cleanly.
#[cfg(all(feature = "corrections", feature = "jvm"))]
#[test]
fn java_classes_in_jars_are_remapped() {
    let old = include_bytes!("data/DefaultLoggingEventBuilder-2.0.12.class");
    let new_class = include_bytes!("data/DefaultLoggingEventBuilder-2.0.13.class");
    let name = "org/slf4j/spi/DefaultLoggingEventBuilder.class";
    let base = [zip_entry(name, old), b"tail".to_vec()].concat();
    let new = [zip_entry(name, new_class), b"tail".to_vec()].concat();
    // The fastest level leaves archives compressed.
    let quick = ndelta::encode_with(&base, &new, ndelta::Options::level(1));
    assert!(quick[0] & 3 != 0, "a core delta");
    assert_eq!(ndelta::decode(&base, &quick).unwrap(), new);
    for level in [3, 5] {
        let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(level));
        assert_eq!(&delta[..2], &[0x20, 5], "level {level}: class maps in a container");
        assert_eq!(ndelta::decode(&base, &delta).unwrap(), new, "level {level}");
        let unmapped = ndelta::encode_with(
            &base,
            &new,
            ndelta::Options::level(level).containers(false),
        );
        assert!(delta.len() < unmapped.len(), "level {level}");
        for i in (0..delta.len()).step_by(3) {
            let mut bad = delta.clone();
            bad[i] ^= 0x41;
            let _ = ndelta::decode(&base, &bad);
        }
    }
    // The class's maps (after the layer bytes, the count, the stream and the kind) replaced
    // by maps whose shift overflows.
    let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(3));
    assert_eq!(&delta[2..5], &[1, 0, 1], "one stream of class maps");
    let len_end = 5 + delta[5..].iter().position(|&b| b < 0x80).unwrap() + 1;
    let len = delta[5..len_end].iter().rev().fold(0, |v, &b| v << 7 | usize::from(b & 0x7f));
    let mut bad = [&delta[..5], &[14], &OVERFLOWING_MAPS].concat();
    bad.extend_from_slice(&delta[len_end + len..]);
    assert!(ndelta::decode(&base, &bad).is_err());
}

/// Container and filter deltas decode through the streaming decoder too (the command line
/// uses it), not only through `decode`.
#[cfg(feature = "corrections")]
#[cfg(feature = "std")]
#[test]
fn stream_decoder_takes_container_deltas() {
    let old: Vec<u8> = (0..60_000u32).flat_map(|i| (i % 251).to_le_bytes()).collect();
    let mut changed = old.clone();
    changed[1234] ^= 0x55;
    let base = zip_entry("data.bin", &old);
    let new = zip_entry("data.bin", &changed);
    let delta = ndelta::encode(&base, &new);
    assert_eq!(delta[0], 0x40);
    let mut out = Vec::new();
    ndelta::decode_stream(&base, delta.as_slice(), &mut out, ndelta::DecodeOptions::default()).unwrap();
    assert_eq!(out, new);
}

/// Level 0 writes the fastest level's parse raw: it round-trips text and binaries, including
/// the inexact copies of the binary parse, and damaged deltas fail cleanly.
#[test]
fn level_zero_round_trips() {
    let mut rng = Rng(77);
    let text: Vec<u8> = (0..200_000).map(|i| b"abcdefgh ijklmnop\n"[(i * 7 + i / 13) % 18]).collect();
    let mut edited = text.clone();
    edited.splice(5_000..5_010, b"something new".iter().copied());
    edited[150_000] = b'#';
    let bin_base = bytes(&mut rng, 100_000);
    let mut bin_new = bin_base.clone();
    for k in (0..bin_new.len()).step_by(997) {
        bin_new[k] = bin_new[k].wrapping_add(3);
    }
    for (base, new) in [(&text, &edited), (&bin_base, &bin_new), (&text, &bin_new)] {
        let delta = ndelta::encode_with(base, new, ndelta::Options::level(0));
        assert_eq!(delta[0], 0x50);
        assert_eq!(ndelta::decode(base, &delta).unwrap(), *new);
        assert_eq!(ndelta::decoded_len(base.len(), &delta), Ok(new.len()));
        for _ in 0..300 {
            let mut bad = delta.clone();
            let i = rng.below(bad.len());
            bad[i] ^= 1 << rng.below(8);
            let _ = ndelta::decode(base, &bad);
            assert!(ndelta::decode(base, &delta[..rng.below(delta.len())]).is_err());
        }
    }
}

/// Level 0's header holds the size difference, and a copy to the end leaves its length out:
/// shorter, longer and empty new data, ending in a copy or in literals.
#[test]
fn level_zero_size_difference_and_copy_to_end() {
    let mut rng = Rng(0x10_0e4d);
    let base = text(&mut rng, 20_000);
    let mut cut = base[..12_000].to_vec();
    cut.extend_from_slice(b"inserted text that is new");
    cut.extend_from_slice(&base[15_000..]);
    let mut longer = base.clone();
    longer.splice(100..100, bytes(&mut rng, 3000));
    let mut ends_new = base[..10_000].to_vec();
    ends_new.extend(bytes(&mut rng, 40));
    for (base, new) in [(&base, &cut), (&base, &longer), (&base, &ends_new), (&base, &Vec::new()), (&Vec::new(), &base)] {
        let delta = ndelta::encode_with(base, new, ndelta::Options::level(0));
        assert_eq!(ndelta::decode(base, &delta).unwrap(), *new);
        assert_eq!(ndelta::decoded_len(base.len(), &delta), Ok(new.len()));
    }
    // A single byte that ends the output is the copy to the end.
    let mut one_off = base.clone();
    one_off[5000] ^= 1;
    let delta = ndelta::encode_with(&base, &one_off, ndelta::Options::level(0));
    assert_eq!(ndelta::decode(&base, &delta).unwrap(), one_off);
}

#[test]
fn large_raw_deltas_decode_in_parallel() {
    let mut rng = Rng(0x5eed_1a7e);
    let base = text(&mut rng, 6 << 20);
    let mut new = Vec::new();
    while new.len() < 10 << 20 {
        let len = 1 + rng.below(5000);
        match rng.below(4) {
            0 | 1 => {
                let from = rng.below(base.len() - len);
                new.extend_from_slice(&base[from..from + len]);
            }
            2 if new.len() > len => {
                // Some copies from the new data overlap their source.
                let from = new.len() - 1 - rng.below(len.min(new.len() - 1));
                for k in 0..len {
                    new.push(new[from + k]);
                }
            }
            _ => new.extend(bytes(&mut rng, len.min(64))),
        }
    }
    // Segmented for the plan's logical jobs, so the same delta on any number of threads.
    let reference = ndelta::encode_with(&base, &new, ndelta::Options::level(0).threads(1));
    for threads in [1, 4, 8] {
        let options = ndelta::Options::level(0).threads(threads);
        let delta = ndelta::encode_with(&base, &new, options);
        assert_eq!(delta[0], 0x60);
        assert!(delta == reference, "{threads} threads: other bytes than one thread's");
        let back = ndelta::decode(&base, &delta).unwrap();
        assert!(back == new, "parallel decode differs");
        for cut in [1, delta.len() / 3, delta.len() - 1] {
            assert!(ndelta::decode(&base, &delta[..cut]).is_err());
        }
    }
}

/// A varint as the format writes them: seven bits a byte, low first.
#[allow(clippy::cast_possible_truncation)]
fn varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// A varint read back, and the bytes it took.
fn read_varint(data: &[u8]) -> (u64, usize) {
    let mut v = 0;
    for (k, &b) in data.iter().enumerate() {
        v |= u64::from(b & 0x7f) << (7 * k);
        if b < 0x80 {
            return (v, k + 1);
        }
    }
    panic!("varint cut short: {data:x?}");
}

/// A segmented delta of the least segments the format allows (2^16 bytes, FORMAT.md "Segmented
/// layout"), each segment's body the body of a whole delta of its data at levels 1 to 4 (whose
/// copies start at base position 0, as a segment's with cursor 0), decodes to the data on 1 to 4
/// threads and by every entry point; cut short, it is refused alike on any thread count. Small
/// enough for Miri, which checks the parallel decode's unsafe blocks with it (each thread's
/// writes into its own place of the output, then the output's length set over all of them).
#[test]
#[allow(clippy::cast_possible_truncation)]
fn least_segments_decode_alike_on_threads() {
    const SEGMENT: usize = 1 << 16;
    let mut rng = Rng(0x5e6_0016);
    let base = text(&mut rng, 4096);
    // Copies of the base with a few new bytes: 3 whole segments and a short last one (under Miri,
    // where encoding a segment takes a minute at level 1 and several at level 2, 2 whole ones,
    // all at level 1: still more segments than 2 threads).
    let len = if cfg!(miri) { 2 } else { 3 } * SEGMENT + 1000;
    let mut new = Vec::with_capacity(len + 1024);
    while new.len() < len {
        let from = rng.below(base.len() - 64);
        let n = 64 + rng.below(900).min(base.len() - from - 64);
        new.extend_from_slice(&base[from..from + n]);
        if rng.below(4) == 0 {
            new.extend(bytes(&mut rng, 8));
        }
    }
    new.truncate(len);
    let mut delta = Vec::new();
    // Header: the size difference (zigzag; the new data is longer), layout 2, low bits 10; then the
    // segment log.
    varint(&mut delta, ((((new.len() - base.len()) as u64) << 1) << 4) | (2 << 2) | 2);
    varint(&mut delta, 16);
    let mut layouts = Vec::new();
    for (k, piece) in new.chunks(SEGMENT).enumerate() {
        let level = if cfg!(miri) { 1 } else { 1 + (k % 4) as u8 };
        let whole = ndelta::encode_with(&base, piece, ndelta::Options::level(level));
        let (head, used) = read_varint(&whole);
        let layout = (head >> 2) & 3;
        assert!(head & 3 == 2 && layout != 2, "level {level}: not a one-stream coded delta: {:x?}", &whole[..whole.len().min(8)]);
        let body = &whole[used..];
        varint(&mut delta, 0);
        varint(&mut delta, ((body.len() as u64) << 2) | layout);
        delta.extend_from_slice(body);
        layouts.push(layout);
    }
    assert_eq!(ndelta::decoded_len(base.len(), &delta), Ok(new.len()));
    for threads in 1..=4 {
        let back = ndelta::decode_with(&base, &delta, ndelta::DecodeOptions::default().threads(threads));
        assert!(back.as_deref() == Ok(&new[..]), "{threads} threads, segment layouts {layouts:?}: {:?}", back.map(|b| b.len()));
    }
    #[cfg(feature = "std")]
    assert!(decoded_everywhere(&base, &delta, 4096).unwrap() == new, "entry points disagree");
    // Cut inside the second segment's body and inside the last: refused, the same on any count.
    for cut in [delta.len() / 2, delta.len() - 1] {
        let one = ndelta::decode_with(&base, &delta[..cut], ndelta::DecodeOptions::default().threads(1));
        assert!(one.is_err(), "cut at {cut} decoded");
        for threads in 2..=4 {
            let got = ndelta::decode_with(&base, &delta[..cut], ndelta::DecodeOptions::default().threads(threads));
            assert_eq!(got.map(|b| b.len()), one.clone().map(|b| b.len()), "cut at {cut}, {threads} threads");
        }
    }
}

/// A small text and an edit of it round-trip at every level, 0 to 6 (level 0's raw delta, the
/// fast layout at 1 to 3, the inline layout at 4 to 6), each level decoding what it wrote. Small
/// enough for Miri, which checks the encoders' and decoders' unsafe blocks with it (the index's
/// fetches ahead, the decoders' writes into the output's room and its length set after); there
/// levels 0 to 4 only (2.5 minutes: encoding at 5 and 6 took 2.5 and 5 more, for the inline layout
/// level 4 already decodes).
#[test]
fn small_text_round_trips_at_every_level() {
    let mut rng = Rng(0x1e7e_1500);
    let base = text(&mut rng, if cfg!(miri) { 1500 } else { 6000 });
    let new = mutate(&mut rng, &base, 12);
    for level in 0..=if cfg!(miri) { 4 } else { 6 } {
        let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(level));
        let back = ndelta::decode(&base, &delta);
        assert!(back.as_deref() == Ok(&new[..]), "level {level}: {:?}", back.map(|b| b.len()));
    }
}

#[cfg(feature = "std")]
#[test]
fn level0_stream_decode_writes_pieces_or_falls_back() {
    let mut rng = Rng(0xd1ec_7a11);
    let base = text(&mut rng, 200_000);
    // A small edit (base copies and literals only) and repetitive new data (copies from itself).
    let mut edited = base.clone();
    edited.splice(1000..1010, b"changed text".iter().copied());
    let mut repetitive = base[..5000].to_vec();
    for _ in 0..20 {
        repetitive.extend_from_slice(b"the same line again and again\n");
    }
    let mut cases = vec![edited, repetitive];
    for _ in 0..40 {
        let edits = 1 + rng.below(200);
        cases.push(mutate(&mut rng, &base, edits));
    }
    for new in cases {
        let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(0));
        let mut out = Vec::new();
        ndelta::decode_stream(&base, &delta[..], &mut out, ndelta::DecodeOptions::default()).unwrap();
        assert!(out == new, "stream decode differs");
        for cut in [1, delta.len() / 2, delta.len() - 1] {
            assert!(ndelta::decode_stream(&base, &delta[..cut], &mut Vec::new(), ndelta::DecodeOptions::default()).is_err());
        }
    }
}

/// A little-endian ELF64 file whose one RELA table holds an entry per `(offset, addend)`.
fn elf_with_relocations(entries: &[(u64, u64)], filler: &[u8]) -> Vec<u8> {
    let table = 0x100;
    let mut data = vec![0u8; table];
    data[..6].copy_from_slice(b"\x7fELF\x02\x01");
    for &(offset, addend) in entries {
        data.extend_from_slice(&offset.to_le_bytes());
        data.extend_from_slice(&8u64.to_le_bytes());
        data.extend_from_slice(&addend.to_le_bytes());
    }
    let size = data.len() - table;
    data.extend_from_slice(filler);
    let shoff = data.len();
    data[0x28..0x30].copy_from_slice(&(shoff as u64).to_le_bytes());
    data[0x3a..0x3c].copy_from_slice(&0x40u16.to_le_bytes());
    data[0x3c..0x3e].copy_from_slice(&2u16.to_le_bytes());
    let mut header = [0u8; 0x40];
    data.extend_from_slice(&header);
    header[4..8].copy_from_slice(&4u32.to_le_bytes());
    header[0x18..0x20].copy_from_slice(&(table as u64).to_le_bytes());
    header[0x20..0x28].copy_from_slice(&(size as u64).to_le_bytes());
    header[0x38..0x40].copy_from_slice(&24u64.to_le_bytes());
    data.extend_from_slice(&header);
    data
}

#[test]
fn elf_relocation_tables_are_filtered() {
    let mut rng = Rng(0x05ee_de1f);
    let addends: Vec<u64> = (0..3000).map(|_| 0x40_0000 + rng.next() % 0x10_0000).collect();
    let filler: Vec<u8> = (0..20_000).map(|_| rng.next().to_le_bytes()[0]).collect();
    let base_entries: Vec<(u64, u64)> =
        addends.iter().enumerate().map(|(k, &a)| (0x20_0000 + 8 * k as u64, a)).collect();
    // The table moved, one entry came in, and the code its pointers point to moved.
    let mut new_entries: Vec<(u64, u64)> = base_entries
        .iter()
        .map(|&(offset, addend)| (offset + 0x1040, addend + 0x230))
        .collect();
    new_entries.insert(1500, (new_entries[1499].0 + 4, 0x41_2345));
    for e in &mut new_entries[1501..] {
        e.0 += 8;
    }
    let base = elf_with_relocations(&base_entries, &filler);
    let new = elf_with_relocations(&new_entries, &filler);
    let delta = ndelta::encode(&base, &new);
    assert_eq!(delta[0], 0x20);
    assert!(delta.len() < 2000, "{}", delta.len());
    assert_eq!(ndelta::decode(&base, &delta).unwrap(), new);
    #[cfg(feature = "std")]
    {
        let mut out = Vec::new();
        ndelta::decode_stream(&base, &delta[..], &mut out, ndelta::DecodeOptions::default()).unwrap();
        assert_eq!(out, new);
        let mut owned = base.clone();
        out.clear();
        ndelta::decode_stream_mut(&mut owned, &delta[..], &mut out, ndelta::DecodeOptions::default()).unwrap();
        assert_eq!(out, new);
        assert_eq!(owned, base);
    }
    // Truncated tables and headers pointing past the end are left as they are.
    let mut cut = new.clone();
    cut.truncate(new.len() - 10);
    check(&base, &cut);
    check(&cut, &new);
}

/// A PE32+ image whose one section holds base relocation blocks, one per page of `pages`,
/// each with an entry per offset of `offsets` (64-bit pointer type).
#[allow(clippy::cast_possible_truncation)]
fn pe_with_relocations(pages: &[u32], offsets: &[u16]) -> Vec<u8> {
    let raw = 0x400;
    let mut table = Vec::new();
    for &page in pages {
        table.extend_from_slice(&page.to_le_bytes());
        table.extend_from_slice(&(8 + 2 * offsets.len() as u32).to_le_bytes());
        for &o in offsets {
            table.extend_from_slice(&(0xa000 | o).to_le_bytes());
        }
    }
    let mut data = vec![0u8; raw];
    data[..2].copy_from_slice(b"MZ");
    data[0x3c] = 0x40;
    data[0x40..0x44].copy_from_slice(b"PE\0\0");
    data[0x44..0x46].copy_from_slice(&0x8664u16.to_le_bytes());
    data[0x46] = 1;
    data[0x54] = 0xf0;
    let header = 0x58;
    data[header..header + 2].copy_from_slice(&0x20bu16.to_le_bytes());
    data[header + 108] = 16;
    let size = table.len() as u32;
    data[header + 152..header + 156].copy_from_slice(&0x1000u32.to_le_bytes());
    data[header + 156..header + 160].copy_from_slice(&size.to_le_bytes());
    let section = header + 0xf0;
    for (k, v) in [size, 0x1000, size, raw as u32].iter().enumerate() {
        data[section + 8 + 4 * k..section + 12 + 4 * k].copy_from_slice(&v.to_le_bytes());
    }
    data.extend_from_slice(&table);
    data
}

#[test]
fn pe_relocations_are_filtered() {
    let pages: Vec<u32> = (0..400).map(|k| 0x10_0000 + 0x1000 * k).collect();
    let offsets: Vec<u16> = (0..60).map(|k| 0x40 * k).collect();
    let base = pe_with_relocations(&pages, &offsets);
    // The data moved by 3 pages and 16 bytes.
    let moved_pages: Vec<u32> = pages.iter().map(|p| p + 0x3000).collect();
    let moved: Vec<u16> = offsets.iter().map(|o| o + 0x10).collect();
    let new = pe_with_relocations(&moved_pages, &moved);
    let delta = ndelta::encode(&base, &new);
    assert_eq!(&delta[..2], &[0x20, 7]);
    assert!(delta.len() < 600, "{}", delta.len());
    assert_eq!(ndelta::decode(&base, &delta).unwrap(), new);
    #[cfg(feature = "std")]
    {
        let mut out = Vec::new();
        ndelta::decode_stream(&base, &delta[..], &mut out, ndelta::DecodeOptions::default()).unwrap();
        assert_eq!(out, new);
        let mut owned = base.clone();
        out.clear();
        ndelta::decode_stream_mut(&mut owned, &delta[..], &mut out, ndelta::DecodeOptions::default()).unwrap();
        assert_eq!(out, new);
        assert_eq!(owned, base);
    }
    // Blocks running past the table are left as they are.
    let mut cut = new.clone();
    cut[0x400 + 4] = 0xff;
    check(&base, &cut);
}

#[test]
fn table_rows_a_day_apart_roundtrip() {
    // One row per county and day: each new row copies the row a day before, whose distance
    // moves by a byte or two as the numbers' widths change (near target distances).
    let mut rng = Rng(0x5eed_7ab1e);
    let counties: Vec<String> = (0..600).map(|k| format!("USA-{:05},County {k},State {}", 1000 + k * 7, k % 50)).collect();
    let mut cases: Vec<usize> = (0..counties.len()).map(|_| rng.below(5000)).collect();
    let mut days = Vec::new();
    for day in 0..12 {
        let mut text = String::new();
        for (c, name) in counties.iter().enumerate() {
            cases[c] += rng.below(40);
            let avg = cases[c] * 100 / 7;
            let line = format!("2023-03-{:02},{name},{},{}.{:02},{}\n", day + 1, cases[c], avg / 100, avg % 100, rng.below(3));
            text.push_str(&line);
        }
        days.push(text);
    }
    let base = days[..8].concat().into_bytes();
    let new = days[4..].concat().into_bytes();
    for level in 0..=ndelta::Options::MAX_LEVEL {
        let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(level));
        assert_eq!(ndelta::decode(&base, &delta).unwrap(), new, "level {level}");
    }
}

/// A segment whose base cursor lies past the end of the base is corrupt for both decoders
/// (the streaming one used to decode it; found by fuzzing).
#[cfg(feature = "std")]
#[test]
fn segment_cursor_past_the_base_is_corrupt() {
    let base: Vec<u8> = b"fn main() { let x = 1; }\n".iter().copied().cycle().take(4096).collect();
    let delta = [
        0xfa, 0xdb, 0x01, 0x21, 0x80, 0x5d, 0x11, 0xde, 0x01, 0, 0, 0, 0, 0, 0, 0x33, 0x02,
        0x31, 0xc6, 0xf8, 0x3d, 0x98, 0x9f, 0x13, 0x00, 0xd0, 0x20, 0xf8, 0x0f, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0x43, 0x4f, 0x52, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xf3, 0x24, 0xbb, 0x09,
        0xe7, 0x24,
    ];
    assert_eq!(ndelta::decoded_len(base.len(), &delta), Ok(3216));
    assert_eq!(ndelta::decode(&base, &delta), Err(ndelta::Error::Corrupt));
    assert!(ndelta::decode_stream(&base, &delta[..], std::io::sink(), ndelta::DecodeOptions::default()).is_err());
}

#[cfg(feature = "std")]
#[test]
fn segmented_stream_decode_matches_and_fails_cleanly() {
    // Binary data large enough for many segments, decoded by workers and written in order.
    let mut rng = Rng(0x5e9_57ea);
    let base: Vec<u8> = (0..12 << 20).map(|_| (rng.next() >> 56) as u8 & 0x1f).collect();
    let mut new = base.clone();
    for _ in 0..400 {
        let at = rng.below(new.len() - 64);
        let len = 1 + rng.below(48);
        for b in &mut new[at..at + len] {
            *b = (rng.next() >> 56) as u8;
        }
    }
    let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(1).threads(4));
    let mut out = Vec::new();
    ndelta::decode_stream(&base, &delta[..], &mut out, ndelta::DecodeOptions::default()).unwrap();
    if out != new {
        let at = out.iter().zip(&new).position(|(a, b)| a != b).unwrap_or(out.len().min(new.len()));
        panic!(
            "stream decode differs at offset {at} (got {} B, want {} B; got {:02x?}, want {:02x?})",
            out.len(),
            new.len(),
            &out[at..out.len().min(at + 16)],
            &new[at..new.len().min(at + 16)],
        );
    }
    for cut in [delta.len() / 3, delta.len() / 2, delta.len() - 1] {
        assert!(ndelta::decode_stream(&base, &delta[..cut], &mut Vec::new(), ndelta::DecodeOptions::default()).is_err());
    }
    for k in 1..8 {
        let mut damaged = delta.clone();
        let at = damaged.len() * k / 8;
        damaged[at] ^= 0x5a;
        let mut out = Vec::new();
        let back = ndelta::decode_stream(&base, &damaged[..], &mut out, ndelta::DecodeOptions::default());
        assert!(back.is_err() || out != new, "damaged byte {at} decoded unchanged");
    }
}

#[test]
fn tiny_binary_new_data_roundtrips() {
    // Model flags in the inline modes' literal count may exceed the new data's length.
    let new = [0u8, 0, 0, 0, 0, 3, 0, 3, 42];
    for level in 0..=ndelta::Options::MAX_LEVEL {
        let delta = ndelta::encode_with(b"", &new, ndelta::Options::level(level));
        assert_eq!(ndelta::decode(b"", &delta).unwrap(), new, "level {level}");
    }
}

#[test]
fn renamed_identifier_costs_little_per_place() {
    let mut rng = Rng(77);
    let mut base = Vec::new();
    for _ in 0..300 {
        let len = 40 + rng.below(200);
        base.extend_from_slice(&text(&mut rng, len));
        base.extend_from_slice(b" old_name(");
    }
    let new = String::from_utf8(base.clone()).unwrap().replace("old_name", "new_name_2");
    let new = new.into_bytes();
    check(&base, &new);
    for level in [3, 5] {
        let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(level));
        assert!(delta.len() < 150, "level {level}: {} bytes", delta.len());
    }
}

#[test]
fn smallest_level_codes_new_text_with_the_base_s_byte_statistics() {
    let syllables = ["ka", "to", "ri", "shi", "mo", "ne", "ru", "ya", "ze", "fu", "lo", "wi"];
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    // Words of `len` syllables: those of new text are new, their byte pairs are not.
    let mut text = |words: usize, len: usize| {
        let mut out = String::new();
        for _ in 0..words {
            for _ in 0..len {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                out.push_str(syllables[(state % 12) as usize]);
            }
            out.push(if state.is_multiple_of(11) { '\n' } else { ' ' });
        }
        out
    };
    let base = text(20_000, 2);
    let mut new = base.clone();
    for at in [10_000, 40_000, 90_000] {
        let insert = text(200, 5);
        new.insert_str(at, &insert);
    }
    let (base, new) = (base.into_bytes(), new.into_bytes());
    let small = ndelta::encode_with(&base, &new, ndelta::Options::level(5));
    let smallest = ndelta::encode_with(&base, &new, ndelta::Options::level(6));
    assert_eq!(ndelta::decode(&base, &smallest).unwrap(), new);
    assert!(smallest.len() < small.len(), "{} vs {}", smallest.len(), small.len());
}

/// A decoder built without a layer names the feature it lacks.
#[test]
fn missing_features_are_named() {
    let base = b"some base text";
    #[cfg(not(feature = "containers"))]
    {
        assert_eq!(ndelta::decode(base, &[0x40, 4, 0]), Err(ndelta::Error::MissingFeature("containers")));
        assert_eq!(ndelta::decoded_len(base.len(), &[0x40, 0]), Err(ndelta::Error::MissingFeature("containers")));
    }
    #[cfg(not(feature = "base64"))]
    assert_eq!(ndelta::decode(base, &[0x70, 4, 0]), Err(ndelta::Error::MissingFeature("base64")));
    #[cfg(all(feature = "containers", not(feature = "xz")))]
    assert_eq!(ndelta::decode(base, &[0x30, 4, 0]), Err(ndelta::Error::MissingFeature("xz")));
    #[cfg(all(feature = "containers", not(feature = "zstd")))]
    assert_eq!(ndelta::decode(base, &[0x40, 64, 4, 0]), Err(ndelta::Error::MissingFeature("zstd")));
    // A container scan allowing corrected streams (flag 16).
    #[cfg(all(feature = "containers", not(feature = "corrections")))]
    assert_eq!(ndelta::decode(base, &[0x40, 16, 4, 0]), Err(ndelta::Error::MissingFeature("corrections")));
        #[cfg(not(feature = "fonts"))]
    {
        assert_eq!(ndelta::decode(base, &[0x80, 4, 0]), Err(ndelta::Error::MissingFeature("fonts")));
        assert_eq!(ndelta::decoded_len(base.len(), &[0x80, 4, 0]), Err(ndelta::Error::MissingFeature("fonts")));
    }
        // A DEX filter (10) with a map table of one byte.
    #[cfg(not(feature = "jvm"))]
    assert_eq!(ndelta::decode(base, &[0x20, 10, 1, 0, 0x02]), Err(ndelta::Error::MissingFeature("jvm")));
    #[cfg(not(feature = "words"))]
    {
        assert_eq!(ndelta::decode(base, &[0xa0, 4, 0]), Err(ndelta::Error::MissingFeature("words")));
        assert_eq!(ndelta::decoded_len(base.len(), &[0xa0, 4]), Err(ndelta::Error::MissingFeature("words")));
    }
    assert_eq!(ndelta::decode(base, &[0xd0]), Err(ndelta::Error::UnsupportedVersion));
}

/// A level-6 delta coding literals by context mixing (written by a build with `cm`) decodes
/// with the feature and is refused, by name, without it.
#[test]
fn context_mixing_needs_its_feature() {
    let base = include_bytes!("data/cm-base.txt");
    let new = include_bytes!("data/cm-new.txt");
    let delta = include_bytes!("data/cm-level6.delta");
    #[cfg(feature = "cm")]
    assert_eq!(ndelta::decode(base, delta).unwrap(), new);
    #[cfg(not(feature = "cm"))]
    {
        let _ = new;
        assert_eq!(ndelta::decode(base, delta), Err(ndelta::Error::MissingFeature("cm")));
    }
}

/// A valid stored (method 0) zip archive with a central directory and EOCD.
#[cfg(all(feature = "std", feature = "containers"))]
fn stored_zip(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut dir = Vec::new();
    for &(name, data, crc) in entries {
        let off = u32::try_from(out.len()).unwrap();
        let data_len = u32::try_from(data.len()).unwrap();
        let name_len = u16::try_from(name.len()).unwrap();
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&data_len.to_le_bytes());
        out.extend_from_slice(&data_len.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);

        dir.extend_from_slice(b"PK\x01\x02");
        dir.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        dir.extend_from_slice(&crc.to_le_bytes());
        dir.extend_from_slice(&data_len.to_le_bytes());
        dir.extend_from_slice(&data_len.to_le_bytes());
        dir.extend_from_slice(&name_len.to_le_bytes());
        dir.extend_from_slice(&[0u8; 12]);
        dir.extend_from_slice(&off.to_le_bytes());
        dir.extend_from_slice(name.as_bytes());
    }
    let cd_off = u32::try_from(out.len()).unwrap();
    let cd_len = u32::try_from(dir.len()).unwrap();
    let count = u16::try_from(entries.len()).unwrap();
    out.extend_from_slice(&dir);
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_len.to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    out
}

/// `Options::big_streams(true)` bypasses `Limits::archive_stream_from` so a large archive with a
/// changed entry is encoded in memory instead of via the streaming archive-group path.
#[cfg(all(feature = "std", feature = "containers"))]
#[test]
fn big_streams_bypasses_archive_stream_from() {
    const LIMITS: ndelta::Limits = ndelta::Limits::new()
        .stream_segment_log(16)
        .archive_stream_from(Some(1 << 20));
    let mut rng = Rng(0xb165_7ea3);
    let mut payload = text(&mut rng, 1_060_000);
    let base = stored_zip(&[("payload.txt", &payload, 0x1111_1111)]);
    payload[500_000..500_032].copy_from_slice(b"CHANGED_ENTRY_BYTES_0123456789ab");
    let new = stored_zip(&[("payload.txt", &payload, 0x2222_2222)]);

    let opts_stream = ndelta::Options::level(2).threads(1).limits(LIMITS);
    let opts_big = opts_stream.big_streams(true);

    let delta_stream = ndelta::encode_with(&base, &new, opts_stream);
    let delta_big = ndelta::encode_with(&base, &new, opts_big);

    let (layers_stream, _, _) = ndelta::describe(base.len(), &delta_stream).unwrap();
    let (layers_big, _, _) = ndelta::describe(base.len(), &delta_big).unwrap();
    assert!(
        layers_stream.iter().any(|l| l.contains("64 KiB")),
        "default big_streams(false) should use archive streaming (64 KiB segments), got {layers_stream:?}"
    );
    assert!(
        !layers_big.iter().any(|l| l.contains("64 KiB")),
        "big_streams(true) must bypass archive_stream_from, got {layers_big:?}"
    );
    assert_ne!(delta_stream, delta_big);
    assert_eq!(ndelta::decode(&base, &delta_stream).unwrap(), new);
    assert_eq!(ndelta::decode(&base, &delta_big).unwrap(), new);
}

/// Cross-layer composition: `History` + `Check` + `Container` round-trips through `decode` and
/// `Chain` and reports all three layers in `describe`.
#[cfg(all(feature = "std", feature = "corrections"))]
#[test]
fn history_check_and_container_compose() {
    use ndelta::Version;
    let mut rng = Rng(0xc0de_51a7);
    let a0 = text(&mut rng, 40_000);
    let a1 = text(&mut rng, 40_000);
    let b0 = text(&mut rng, 20_000);
    let mut b2 = b0.clone();
    b2[10_000..10_020].copy_from_slice(b"REVERTED_TO_V0_PLUS!");

    let v0 = [zip_entry("a.txt", &a0), zip_entry("b.txt", &b0)].concat();
    let v1 = [zip_entry("a.txt", &a1), zip_entry("b.txt", &b0)].concat();
    let v2 = [zip_entry("a.txt", &a0), zip_entry("b.txt", &b2)].concat();
    let history = [Version::Data(&v0), Version::Data(&v1)];

    let opts = ndelta::Options::level(5).threads(1).check(true);
    let delta = ndelta::encode_with(&history[..], &v2, opts).unwrap();
    let (layers, _, back) = ndelta::describe(v1.len(), &delta).unwrap();
    assert!(layers.iter().any(|l| l == "check value"), "missing check layer: {layers:?}");
    assert!(layers.iter().any(|l| l.starts_with("history")), "missing history layer: {layers:?}");
    assert!(layers.iter().any(|l| l == "compressed containers"), "missing container layer: {layers:?}");
    assert_eq!(back, 2);
    assert_eq!(ndelta::decode(&history[..], &delta).unwrap(), v2);
    let mut chain = ndelta::Chain::after(&history[..], opts, ndelta::DecodeOptions::default()).unwrap();
    assert_eq!(chain.push(&v2), delta);
    let d01 = ndelta::encode_with(&v0, &v1, opts);
    assert_eq!(ndelta::decode(&[Version::Data(&v0), Version::Delta(&d01)][..], &delta).unwrap(), v2);
}


