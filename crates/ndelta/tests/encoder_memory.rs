//! The encoder's memory on crafted inputs stays within a bound linear in them: the most held at
//! once and the largest single allocation, counted by this test's allocator (the second stands in
//! for 32-bit targets on 64-bit ones: a `Vec` there holds less than 2 GiB). Small inputs whose
//! encoders held hundreds of times their size (C21), and slopes: inputs of a unit repeated 16, 64
//! and 256 times, whose memory must grow no faster than they do (an oracle for amplification
//! that needs no large input: the DEX anchors were cubic in the unit).

#![cfg(feature = "std")]
#![allow(clippy::unwrap_used, clippy::cast_possible_truncation, clippy::cast_precision_loss)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

struct CountingAlloc;

static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_BYTES: AtomicUsize = AtomicUsize::new(0);
static LARGEST: AtomicUsize = AtomicUsize::new(0);

fn record(live: usize, size: usize) {
    PEAK_BYTES.fetch_max(live, Ordering::Relaxed);
    LARGEST.fetch_max(size, Ordering::Relaxed);
}

// SAFETY: forwards directly to `System` while recording live, peak and largest bytes.
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(
            LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed) + layout.size(),
            layout.size(),
        );
        // SAFETY: delegated to System with identical layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: delegated to System with identical pointer and layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(
            LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed) + layout.size(),
            layout.size(),
        );
        // SAFETY: delegated to System with identical layout.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // Counted as an allocator that moves the block: the old one and the new one, then the
        // new one alone.
        record(LIVE_BYTES.load(Ordering::Relaxed) + new_size, new_size);
        if new_size >= layout.size() {
            LIVE_BYTES.fetch_add(new_size - layout.size(), Ordering::Relaxed);
        } else {
            LIVE_BYTES.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
        }
        // SAFETY: delegated to System with identical arguments.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

/// One test at a time: the counts are the process's.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// What `f` returns, the most memory it held at once beyond what was held before, and its largest
/// allocation.
fn measured<R>(f: impl FnOnce() -> R) -> (R, usize, usize) {
    let baseline = LIVE_BYTES.load(Ordering::Relaxed);
    PEAK_BYTES.store(baseline, Ordering::Relaxed);
    LARGEST.store(0, Ordering::Relaxed);
    let r = f();
    (
        r,
        PEAK_BYTES.load(Ordering::Relaxed).saturating_sub(baseline),
        LARGEST.load(Ordering::Relaxed),
    )
}

/// The delta of `new` against `base` at `level` on `threads` threads, the most memory the encode
/// held at once beyond what was held before, and its largest allocation.
#[cfg(feature = "fonts")]
fn encoded(base: &[u8], new: &[u8], level: u8, threads: usize) -> (Vec<u8>, usize, usize) {
    measured(|| ndelta::encode_with(base, new, ndelta::Options::level(level).threads(threads)))
}

/// Inputs of a unit repeated: `make(units)` gives a base and a new version, `encode` their delta.
struct Unit {
    label: &'static str,
    make: fn(usize) -> (Vec<u8>, Vec<u8>),
    encode: fn(&[u8], &[u8]) -> Vec<u8>,
}

/// The unit counts measured.
const UNITS: [usize; 3] = [16, 64, 256];

/// The memory `unit`'s encode holds at 16, 64 and 256 units: within 64 bytes a byte of the inputs
/// and 32 MiB, with no allocation of 2 GiB or more; the delta decodes back. Amplification beyond
/// linear passes the bound as the units grow (the DEX anchors' k^3 pairs took 268 MB for 9 KB at
/// 256 units).
fn linear(unit: &Unit) {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for units in UNITS {
        let (base, new) = (unit.make)(units);
        let (delta, peak, largest) = measured(|| (unit.encode)(&base, &new));
        assert_eq!(
            ndelta::decode(&base, &delta).unwrap(),
            new,
            "{}: {units} units",
            unit.label
        );
        let n = base.len() + new.len();
        assert!(
            largest < 1 << 31,
            "{}: {units} units: one allocation of {largest} bytes",
            unit.label
        );
        assert!(
            peak <= 64 * n + (32 << 20),
            "{}: {units} units: {peak} bytes held for {n} bytes of inputs",
            unit.label
        );
    }
}

/// The time each unit's encode takes at 64 and 256 units (the best of three) grows as the inputs
/// to a power of at most 1.3: work superlinear in the input shows from small ones (the DEX class
/// data walk was quadratic). Wall time: run alone (`--ignored`), on an idle machine.
#[test]
#[ignore = "wall time: run alone, on an idle machine"]
fn encodes_take_time_linear_in_their_inputs() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for unit in all_units() {
        let point = |units: usize| {
            let (base, new) = (unit.make)(units);
            let best = (0..3)
                .map(|_| {
                    let t = std::time::Instant::now();
                    std::hint::black_box((unit.encode)(&base, &new));
                    t.elapsed().as_secs_f64()
                })
                .fold(f64::MAX, f64::min);
            ((base.len() + new.len()) as f64, best)
        };
        let ((n1, t1), (n2, t2)) = (point(64), point(256));
        let exponent = (t2 / t1).ln() / (n2 / n1).ln();
        eprintln!(
            "{}: {t1:.4} s for {n1} bytes, {t2:.4} s for {n2}: exponent {exponent:.2}",
            unit.label
        );
        assert!(
            exponent <= 1.3 || t2 < 0.05,
            "{}: time grows as the inputs to the power {exponent:.2}",
            unit.label
        );
    }
}

/// A TrueType font (`glyf`, `head`, `loca` with long offsets) of `glyphs`.
#[cfg(feature = "fonts")]
fn font(glyphs: &[Vec<u8>]) -> Vec<u8> {
    let mut glyf = Vec::new();
    let mut loca = 0u32.to_be_bytes().to_vec();
    for g in glyphs {
        glyf.extend_from_slice(g);
        glyf.resize(glyf.len().next_multiple_of(2), 0);
        loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());
    }
    let mut head = vec![0u8; 54];
    head[51] = 1;
    let tables: [(&[u8; 4], &Vec<u8>); 3] = [(b"glyf", &glyf), (b"head", &head), (b"loca", &loca)];
    let mut out = vec![0, 1, 0, 0, 0, 3, 0, 32, 0, 1, 0, 16];
    let mut at = 12 + 16 * tables.len();
    for (tag, t) in tables {
        out.extend_from_slice(&tag[..]);
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&(at as u32).to_be_bytes());
        out.extend_from_slice(&(t.len() as u32).to_be_bytes());
        at += t.len().next_multiple_of(4);
    }
    for (_, t) in tables {
        out.extend_from_slice(t);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    out
}

/// A simple glyph of one contour of `points` points on the curve that do not move, in runs of
/// 256 repeated flags (2 bytes a run), with `instructions` bytes of instructions.
#[cfg(feature = "fonts")]
fn still_glyph(points: usize, instructions: usize) -> Vec<u8> {
    let mut g = vec![0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
    g.extend_from_slice(&((points - 1) as u16).to_be_bytes());
    g.extend_from_slice(&(instructions as u16).to_be_bytes());
    g.extend((0..instructions).map(|k| k as u8));
    let mut left = points;
    while left > 0 {
        let run = left.min(256);
        g.extend_from_slice(&if run > 1 {
            vec![0x39, (run - 1) as u8]
        } else {
            vec![0x31]
        });
        left -= run;
    }
    g
}

/// Fonts of glyphs of 20,000 points that do not move (170 bytes each): their streams take 5
/// bytes a point, 600 times the font, and the encoder made them whole before it found the form
/// too large to code (C18 open item 2: 2.2 MB asked for 1.3 GB). Now the streams stop past what
/// the font layer takes, and the encode holds within 64 bytes a byte of the two fonts, on one
/// thread and several.
#[cfg(feature = "fonts")]
#[test]
fn degenerate_fonts_encode_within_64_bytes_a_byte() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let base = font(
        &(0..400)
            .map(|k| still_glyph(20_000 + k, 0))
            .collect::<Vec<_>>(),
    );
    let new = font(
        &(0..400)
            .map(|k| still_glyph(20_000 + k, k % 3))
            .collect::<Vec<_>>(),
    );
    for threads in [1, 4] {
        let (delta, peak, _) = encoded(&base, &new, 3, threads);
        assert_eq!(ndelta::decode(&base, &delta).unwrap(), new);
        let most = 64 * (base.len() + new.len()) + (16 << 20);
        assert!(
            peak <= most,
            "threads {threads}: {peak} bytes held for {} + {}",
            base.len(),
            new.len()
        );
    }
}

/// A DEX file as the decode fuzz target's base (40 strings, types, fields and methods "nameNN",
/// one proto), its classes and data after it as `extra` writes them, given where the class
/// definitions (`classes` of type 0) start and where the data starts.
#[cfg(feature = "jvm")]
fn dex(classes: usize, extra: impl FnOnce(&mut Vec<u8>, usize)) -> Vec<u8> {
    let n = 40;
    let (str_off, type_off) = (0x70, 0x70 + 4 * n);
    let (proto_off, field_off) = (type_off + 4 * n, type_off + 4 * n + 12);
    let (method_off, class_off) = (field_off + 8 * n, field_off + 16 * n);
    let mut d = vec![0u8; class_off + 32 * classes];
    d[..8].copy_from_slice(b"dex\n035\0");
    let put = |d: &mut [u8], at: usize, v: usize| {
        d[at..at + 4].copy_from_slice(&(v as u32).to_le_bytes());
    };
    let tables = [
        (n, str_off),
        (n, type_off),
        (1, proto_off),
        (n, field_off),
        (n, method_off),
        (classes, class_off),
    ];
    for (k, (count, off)) in tables.into_iter().enumerate() {
        put(&mut d, 0x38 + 8 * k, count);
        put(&mut d, 0x3c + 8 * k, off);
    }
    for i in 0..n {
        let at = d.len();
        put(&mut d, str_off + 4 * i, at);
        d.extend_from_slice(format!("\x06name{i:02}\0").as_bytes());
        put(&mut d, type_off + 4 * i, i);
        d[field_off + 8 * i..field_off + 8 * i + 2].copy_from_slice(&(i as u16).to_le_bytes());
        put(&mut d, field_off + 8 * i + 4, i);
        d[method_off + 8 * i..method_off + 8 * i + 2].copy_from_slice(&(i as u16).to_le_bytes());
        put(&mut d, method_off + 8 * i + 4, i);
    }
    d.resize(d.len().next_multiple_of(4), 0);
    extra(&mut d, class_off);
    d
}

/// A class whose annotation directory has `units` parameter annotations, all naming one list of
/// `units` annotation sets, each the same set of `units` entries: the encoder walked k^3 pairs.
#[cfg(feature = "jvm")]
const DEX_LISTS: Unit = Unit {
    label: "DEX annotation lists",
    make: |units| (dex_lists(units, 0), dex_lists(units, 1)),
    encode: |b, n| ndelta::encode_with(b, n, ndelta::Options::level(1).threads(1)),
};

#[cfg(feature = "jvm")]
fn dex_lists(units: usize, salt: u8) -> Vec<u8> {
    dex(1, |d, class_off| {
        let word = |d: &mut Vec<u8>, v: usize| d.extend_from_slice(&(v as u32).to_le_bytes());
        let set = d.len();
        word(d, units);
        for _ in 0..units {
            word(d, set);
        }
        let list = d.len();
        word(d, units);
        for _ in 0..units {
            word(d, set);
        }
        let dir = d.len();
        d.extend_from_slice(&[0; 12]);
        word(d, units);
        for i in 0..units {
            word(d, i % 40);
            word(d, list);
        }
        d.push(salt);
        d[class_off + 20..class_off + 24].copy_from_slice(&(dir as u32).to_le_bytes());
    })
}

/// `units` * 4 base classes of one type, each with its own class data, against a new class of
/// `units` * 64 methods: its class data was walked for each base class (quadratic).
#[cfg(feature = "jvm")]
const DEX_CLASS_DATA: Unit = Unit {
    label: "DEX class data",
    make: |units| {
        let classes = 4 * units;
        let base = dex(classes, |d, class_off| {
            let empty = d.len();
            d.extend(std::iter::repeat_n(0u8, classes + 4));
            for c in 0..classes {
                d[class_off + 32 * c + 24..class_off + 32 * c + 28]
                    .copy_from_slice(&((empty + c) as u32).to_le_bytes());
            }
        });
        let new = dex(1, |d, class_off| {
            let data = d.len();
            d[class_off + 24..class_off + 28].copy_from_slice(&(data as u32).to_le_bytes());
            let methods = 64 * units;
            d.extend_from_slice(&[0, 0]);
            let mut v = methods;
            while v >= 0x80 {
                d.push((v as u8 & 0x7f) | 0x80);
                v >>= 7;
            }
            d.push(v as u8);
            d.push(0);
            for _ in 0..methods {
                d.extend_from_slice(&[1, 1, 0]);
            }
        });
        (base, new)
    },
    encode: |b, n| ndelta::encode_with(b, n, ndelta::Options::level(1).threads(1)),
};

/// Fonts of `units` glyphs of 65,000 points that do not move (260 bytes each): their streams took
/// 5 bytes a point (C18 open item 2: at 256 units, 84 MB for 133 KB).
#[cfg(feature = "fonts")]
const FONTS: Unit = Unit {
    label: "degenerate fonts",
    make: |units| {
        let base = font(
            &(0..units)
                .map(|k| still_glyph(65_000 + k, 0))
                .collect::<Vec<_>>(),
        );
        let new = font(
            &(0..units)
                .map(|k| still_glyph(65_000 + k, k % 3))
                .collect::<Vec<_>>(),
        );
        (base, new)
    },
    encode: |b, n| ndelta::encode_with(b, n, ndelta::Options::level(3).threads(2)),
};

/// `units` runs of 4 KiB of NULs, each before a named gzip member (the scan's candidates search
/// the NULs for a name's end): the search held 8 bytes a NUL before the first candidate (C20
/// sweep N1).
#[cfg(feature = "containers")]
const NUL_RUNS: Unit = Unit {
    label: "NUL runs and named gzip",
    make: |units| (nul_runs(units, 0), nul_runs(units, 1)),
    encode: |b, n| ndelta::encode_with(b, n, ndelta::Options::level(2).threads(1)),
};

#[cfg(feature = "containers")]
fn nul_runs(units: usize, salt: usize) -> Vec<u8> {
    let member = |k: usize, salt: usize| {
        let text: Vec<u8> = (0..2000)
            .flat_map(|i| format!("line {} {}\n", (i * 7 + k) % 101, salt).into_bytes())
            .collect();
        let mut out = vec![0x1f, 0x8b, 8, 8, 0, 0, 0, 0, 0, 3];
        out.extend_from_slice(format!("member{k}.txt\0").as_bytes());
        out.extend_from_slice(&miniz_oxide::deflate::compress_to_vec(&text, 6));
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&(text.len() as u32).to_le_bytes());
        out
    };
    let mut d = Vec::new();
    for k in 0..units {
        d.extend(std::iter::repeat_n(0u8, 4096));
        d.extend(member(k, salt * (k % 2)));
    }
    d
}

/// Text of `units` * 4 KiB words, edited every few bytes, at levels 3 and 5 (the joined fast
/// coding and the parser hold items and operations by the byte; C20 sweep N11, N12).
fn edited_text(units: usize) -> (Vec<u8>, Vec<u8>) {
    {
        let mut x = 0x2545_f491u32;
        let mut word = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            [
                "delta", "base", "copy", "run", "table", "seed", "unit", "slope",
            ][(x % 8) as usize]
        };
        let base: Vec<u8> = (0..units * 600)
            .flat_map(|_| format!("{} ", word()).into_bytes())
            .collect();
        let mut new = base.clone();
        for (k, b) in new.iter_mut().enumerate() {
            if k % 5 == 0 {
                *b = b.wrapping_add(1);
            }
        }
        (base, new)
    }
}

const TEXT_3: Unit = Unit {
    label: "edited text, level 3",
    make: edited_text,
    encode: |b, n| ndelta::encode_with(b, n, ndelta::Options::level(3).threads(1)),
};

const TEXT_5: Unit = Unit {
    label: "edited text, level 5",
    make: edited_text,
    encode: |b, n| ndelta::encode_with(b, n, ndelta::Options::level(5).threads(1)),
};

/// Two versions of `units` * 4 KiB of one byte value pushed through a `Chain` (a fingerprint cut
/// every byte: 16 bytes a byte; C20 sweep N7); the delta checked is the second's against the
/// first.
const HISTORY: Unit = Unit {
    label: "constant history",
    make: |units| (vec![0x6e; units * 4096], vec![0x6e; units * 4096 + 7]),
    encode: |b, n| {
        let mut chain = ndelta::Chain::new(ndelta::Options::level(2).threads(1));
        std::hint::black_box((chain.push(b), chain.push(n)));
        ndelta::encode_with(b, n, ndelta::Options::level(2).threads(1))
    },
};

/// Every unit this build has.
fn all_units() -> Vec<Unit> {
    #[allow(unused_mut)] // without the features that add some
    let mut units = vec![TEXT_3, TEXT_5, HISTORY];
    #[cfg(feature = "jvm")]
    units.extend([DEX_LISTS, DEX_CLASS_DATA]);
    #[cfg(feature = "fonts")]
    units.push(FONTS);
    #[cfg(feature = "containers")]
    units.push(NUL_RUNS);
    #[cfg(feature = "zstd")]
    units.push(ZSTD_SIGNATURES);
    units
}

#[cfg(feature = "jvm")]
#[test]
fn dex_annotation_lists_encode_in_linear_memory() {
    linear(&DEX_LISTS);
}

#[cfg(feature = "jvm")]
#[test]
fn dex_class_data_encodes_in_linear_memory() {
    linear(&DEX_CLASS_DATA);
}

#[cfg(feature = "fonts")]
#[test]
fn degenerate_fonts_encode_in_linear_memory() {
    linear(&FONTS);
}

#[cfg(feature = "containers")]
#[test]
fn nul_runs_before_named_gzip_members_encode_in_linear_memory() {
    linear(&NUL_RUNS);
}

#[test]
fn edited_text_encodes_in_linear_memory() {
    linear(&TEXT_3);
    linear(&TEXT_5);
}

#[test]
fn constant_histories_push_in_linear_memory() {
    linear(&HISTORY);
}

/// `units` * 4 KiB of zstd frame signatures back to back, and a NUL (data without control bytes
/// has no containers looked for), at level 3 on two threads: the container scan tried each
/// ahead on its other threads, its lists holding 170 bytes a signature without a memory limit
/// (160 MB held 6.8 GB; C19).
#[cfg(feature = "zstd")]
const ZSTD_SIGNATURES: Unit = Unit {
    label: "zstd signatures",
    make: |units| (Vec::new(), zstd_signatures(units)),
    encode: |b, n| ndelta::encode_with(b, n, ndelta::Options::level(3).threads(2)),
};

#[cfg(feature = "zstd")]
fn zstd_signatures(units: usize) -> Vec<u8> {
    let mut data = [0x28, 0xb5, 0x2f, 0xfd].repeat(units * 1024);
    data.push(0);
    data
}

/// [`ZSTD_SIGNATURES`] at 1, 4 and 16 MiB: the lists of signatures tried ahead hold at most 4
/// times the data, and the whole encode 16 bytes a byte (56 MB held for 1 MiB before).
#[cfg(feature = "zstd")]
#[test]
fn signatures_tried_ahead_hold_at_most_4_times_the_data() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for units in [256, 1024, 4096] {
        let (base, new) = (ZSTD_SIGNATURES.make)(units);
        let (delta, peak, _) = measured(|| (ZSTD_SIGNATURES.encode)(&base, &new));
        assert_eq!(ndelta::decode(&base, &delta).unwrap(), new);
        assert!(peak <= 16 * new.len() + (32 << 20), "{units} units: {peak} bytes held for {} bytes", new.len());
    }
}

/// Writes the u32 `v` at `at`.
#[cfg(feature = "jvm")]
fn put32(d: &mut [u8], at: usize, v: usize) {
    d[at..at + 4].copy_from_slice(&(v as u32).to_le_bytes());
}

/// [`dex`] with `n` strings, types, fields and methods ("nNNNNN").
#[cfg(feature = "jvm")]
fn dex_n(n: usize, classes: usize, extra: impl FnOnce(&mut Vec<u8>, usize)) -> Vec<u8> {
    let (str_off, type_off) = (0x70, 0x70 + 4 * n);
    let (proto_off, field_off) = (type_off + 4 * n, type_off + 4 * n + 12);
    let (method_off, class_off) = (field_off + 8 * n, field_off + 16 * n);
    let mut d = vec![0u8; class_off + 32 * classes];
    d[..8].copy_from_slice(b"dex
035 ");
    for (k, (count, off)) in [(n, str_off), (n, type_off), (1, proto_off), (n, field_off), (n, method_off), (classes, class_off)].into_iter().enumerate() {
        put32(&mut d, 0x38 + 8 * k, count);
        put32(&mut d, 0x3c + 8 * k, off);
    }
    for i in 0..n {
        let at = d.len();
        put32(&mut d, str_off + 4 * i, at);
        d.extend_from_slice(format!("n{i:05} ").as_bytes());
        put32(&mut d, type_off + 4 * i, i);
        d[field_off + 8 * i..field_off + 8 * i + 2].copy_from_slice(&(i as u16).to_le_bytes());
        put32(&mut d, field_off + 8 * i + 4, i);
        d[method_off + 8 * i..method_off + 8 * i + 2].copy_from_slice(&(i as u16).to_le_bytes());
        put32(&mut d, method_off + 8 * i + 4, i);
    }
    d.resize(d.len().next_multiple_of(4), 0);
    extra(&mut d, class_off);
    d
}

/// `classes` base classes (of types 0, 1, ...) sharing one class data item of `methods` methods
/// with code, each matched to a new class with one such method of its own: the base's methods
/// were paired again for each class (council round 17, Neon H1).
#[cfg(feature = "jvm")]
fn dex_shared(classes: usize, methods: usize) -> (Vec<u8>, Vec<u8>) {
    let base = dex_n(classes, classes, |d, class_off| {
        let shared = d.len();
        d.extend_from_slice(&[0, 0]);
        let mut v = methods;
        while v >= 0x80 {
            d.push((v as u8 & 0x7f) | 0x80);
            v >>= 7;
        }
        d.push(v as u8);
        d.push(0);
        for _ in 0..methods {
            d.extend_from_slice(&[0, 1, 0x70]);
        }
        for c in 0..classes {
            put32(d, class_off + 32 * c, c);
            put32(d, class_off + 32 * c + 24, shared);
        }
    });
    let new = dex_n(classes, classes, |d, class_off| {
        for c in 0..classes {
            put32(d, class_off + 32 * c, c);
            let own = d.len();
            d.extend_from_slice(&[0, 0, 1, 0, 0, 1, 0x70]);
            put32(d, class_off + 32 * c + 24, own);
        }
    });
    (base, new)
}

/// Base classes sharing one class data item, each new one with its own: in linear memory (each
/// shared item's methods were paired again for every class: 16 GB from a 1.1 MB pair; council
/// round 17, Neon H1).
#[cfg(feature = "jvm")]
#[test]
fn dex_class_data_shared_by_classes_encodes_in_linear_memory() {
    linear(&Unit {
        label: "DEX class data shared by classes",
        make: |units| dex_shared(4 * units, 32 * units),
        encode: |b, n| ndelta::encode_with(b, n, ndelta::Options::level(1).threads(1)),
    });
}

/// `ids` string IDs naming one string of `len` bytes, in the base and the new file.
#[cfg(feature = "jvm")]
fn dex_repeated_strings(ids: usize, len: usize, salt: u8) -> Vec<u8> {
    dex(1, |d, _| {
        let long = d.len();
        d.extend_from_slice(&[0x80, 1]);
        d.extend(std::iter::repeat_n(b'x', len));
        d.push(0);
        // Bytes the two files do not share.
        let mut x = 0x9e37_79b9_7f4a_7c15u64 ^ u64::from(salt);
        d.extend((0..4096).map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        }));
        // The string table moved past the data, as many entries as `ids`, each naming it.
        let table = d.len();
        for _ in 0..ids {
            d.extend_from_slice(&(long as u32).to_le_bytes());
        }
        put32(d, 0x38, ids);
        put32(d, 0x3c, table);
    })
}

/// The time an encode of `make(units)` takes at 32 and 256 units (the best of three) grows at most
/// 24 times for 8 times the inputs, or stays under 20 ms: work quadratic in them shows from small
/// ones (64 times). Not ignored: the units are a few milliseconds.
fn encode_time_linear(label: &str, make: fn(usize) -> (Vec<u8>, Vec<u8>)) {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let best = |units: usize| {
        let (base, new) = make(units);
        (0..3)
            .map(|_| {
                let t = std::time::Instant::now();
                std::hint::black_box(ndelta::encode_with(&base[..], &new, ndelta::Options::level(1).threads(1)));
                t.elapsed()
            })
            .min()
            .unwrap()
    };
    let (small, large) = (best(32), best(256));
    assert!(large <= small * 24 || large < std::time::Duration::from_millis(20), "{label}: {small:?} at 32 units, {large:?} at 256");
}

/// String IDs repeating one string's offset: the DEX key maps compared it once an ID (council
/// round 17, Neon M2, Opus2 M2); in time linear in the files.
#[cfg(feature = "jvm")]
#[test]
fn dex_repeated_string_ids_encode_in_time_linear() {
    encode_time_linear("DEX string IDs of one string", |units| (dex_repeated_strings(256 * units, 256 * units, 0), dex_repeated_strings(256 * units, 256 * units, 1)));
}
