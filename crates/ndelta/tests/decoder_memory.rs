//! The decoder's memory on crafted bases and deltas stays within a bound linear in them, with no
//! memory limit set (`max_memory` unset, the default: what `decode` and the CLI do): the most held
//! at once and the largest single allocation, counted by this test's allocator (the second stands
//! in for 32-bit targets on 64-bit ones). Slopes: inputs of a unit repeated 16, 128 and 1,024
//! times, whose memory must grow no faster than they do (an oracle for amplification that needs
//! no large input; the encoder's is `encoder_memory.rs`). And time: 8 times the input in no more
//! than 24 times the time. Council round 16, Neon §3.4, Opus O3: there was none for the decoder,
//! and a font base transformed to 600 times its bytes (H2), a DEX base's remap took time quadratic
//! in it (H1).

#![cfg(feature = "std")]
// The units need their layers' features: without them, the measures are not used.
#![cfg_attr(not(all(feature = "fonts", feature = "jvm")), allow(dead_code))]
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
        record(LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed) + layout.size(), layout.size());
        // SAFETY: delegated to System with identical layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: delegated to System with identical pointer and layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed) + layout.size(), layout.size());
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
    (r, PEAK_BYTES.load(Ordering::Relaxed).saturating_sub(baseline), LARGEST.load(Ordering::Relaxed))
}

/// A base and a delta of a unit repeated: `make(units)` gives them.
struct Unit {
    label: &'static str,
    make: fn(usize) -> (Vec<u8>, Vec<u8>),
}

/// The unit counts measured.
const UNITS: [usize; 3] = [16, 128, 1024];

/// The memory decoding `unit` holds at 16, 128 and 1,024 units, with no memory limit: within 64
/// bytes a byte of the base and the delta and 32 MiB, with no allocation of 2 GiB or more,
/// whatever the result.
fn linear(unit: &Unit) {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for units in UNITS {
        let (base, delta) = (unit.make)(units);
        let (_, peak, largest) = measured(|| ndelta::decode(&base[..], &delta));
        let n = base.len() + delta.len();
        assert!(largest < 1 << 31, "{}: {units} units: one allocation of {largest} bytes", unit.label);
        assert!(peak <= 64 * n + (32 << 20), "{}: {units} units: {peak} bytes held for {n} bytes of base and delta", unit.label);
    }
}

/// A TrueType font of `glyphs` glyphs of 65,535 points that do not move (two bytes of flags for
/// 256 points, canonical at repeat threshold 3): 526 bytes a glyph, whose transformed streams
/// take a byte and more a point (250 times the font).
#[cfg(feature = "fonts")]
fn still_font(glyphs: usize) -> Vec<u8> {
    let n = 65_535usize;
    let mut glyph = vec![0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
    glyph.extend_from_slice(&((n - 1) as u16).to_be_bytes());
    glyph.extend_from_slice(&[0, 0]);
    // On the curve, x and y the same as before; repeated.
    let (mut left, flag) = (n, 0x31u8);
    while left >= 3 {
        let run = left.min(256);
        glyph.extend_from_slice(&[flag | 8, (run - 1) as u8]);
        left -= run;
    }
    glyph.extend(std::iter::repeat_n(flag, left));
    if glyph.len() % 2 == 1 {
        glyph.push(0);
    }
    let glyf: Vec<u8> = (0..glyphs).flat_map(|_| glyph.iter().copied()).collect();
    let loca: Vec<u8> = (0..=glyphs).flat_map(|k| ((k * glyph.len()) as u32).to_be_bytes()).collect();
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

/// A font delta (FORMAT.md, font layer) against a transformed base of repeat threshold 3, of
/// `len` bytes, with any inner delta: the decoder transforms the base first.
#[cfg(feature = "fonts")]
fn font_delta(len: usize) -> Vec<u8> {
    let mut delta = vec![0x80];
    let mut v = len as u64;
    while v >= 0x80 {
        delta.push((v as u8 & 0x7f) | 0x80);
        v >>= 7;
    }
    delta.push(v as u8);
    delta.push(3);
    delta.extend(ndelta::encode_with(&b""[..], b"x", ndelta::Options::level(0)));
    delta
}

/// A base font of degenerate glyphs transforms within the encoder's cap (twice the font and
/// 64 KiB) when decoding too, with no memory limit (it took 600 times its bytes: from a 250-byte
/// history delta, gigabytes; council round 16, Neon H2).
#[cfg(feature = "fonts")]
#[test]
fn font_bases_transform_within_the_cap() {
    linear(&Unit {
        label: "still font base",
        make: |units| {
            let base = still_font(units);
            let delta = font_delta(base.len());
            (base, delta)
        },
    });
}

/// The time decoding `make(units)` takes at 16 and 128 units (the best of three, no memory
/// limit) grows at most 24 times for 8 times the input, or stays under 20 ms: work quadratic in
/// the input shows from small ones (64 times), whatever the result.
fn time_linear(label: &str, make: fn(usize) -> (Vec<u8>, Vec<u8>)) {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let best = |units: usize| {
        let (base, delta) = make(units);
        (0..3)
            .map(|_| {
                let t = std::time::Instant::now();
                let _ = ndelta::decode(&base[..], &delta);
                t.elapsed()
            })
            .min()
            .unwrap()
    };
    let (small, large) = (best(16), best(128));
    assert!(
        large <= small * 24 || large < std::time::Duration::from_millis(20),
        "{label}: {small:?} at 16 units, {large:?} at 128"
    );
}

/// A DEX of its header and one class whose class data lists `n` methods, each with a code item 4
/// bytes after the one before, each `units` code units long: overlapping code items, as no real
/// DEX has.
#[cfg(feature = "jvm")]
fn overlapping_code_items(n: usize, units: usize) -> Vec<u8> {
    let put = |d: &mut [u8], at: usize, v: usize| d[at..at + 4].copy_from_slice(&(v as u32).to_le_bytes());
    let mut d = vec![0u8; 0x90];
    d[..8].copy_from_slice(b"dex\n035\0");
    put(&mut d, 0x60, 1);
    put(&mut d, 0x64, 0x70);
    put(&mut d, 0x70 + 24, 0x90);
    let code = 0x90 + 8 + 8 * n;
    d.extend_from_slice(&[0, 0]);
    let mut v = n;
    while v >= 0x80 {
        d.push((v as u8 & 0x7f) | 0x80);
        v >>= 7;
    }
    d.push(v as u8);
    d.push(0);
    for i in 0..n {
        d.extend_from_slice(&[u8::from(i > 0), 1]);
        // The code offset in 5 bytes (a ULEB128 not minimal).
        let v = code + 4 * i;
        d.extend((0..5).map(|k| (v >> (7 * k) & 0x7f) as u8 | if k < 4 { 0x80 } else { 0 }));
    }
    d.resize(code, 0);
    d.resize(code + 4 * n + 16 + 2 * units, 0);
    for at in (code..d.len() - 3).step_by(4) {
        put(&mut d, at, units);
    }
    d
}

/// A filter-10 delta (FORMAT.md, DEX filter) with maps of empty tables against such a base: the
/// decoder remaps the base first.
#[cfg(feature = "jvm")]
fn dex_delta() -> Vec<u8> {
    let mut delta = vec![0x20, 10, 6, 0, 0, 0, 0, 0, 0];
    delta.extend(ndelta::encode_with(&b""[..], b"x", ndelta::Options::level(0)));
    delta
}

/// The decoder's DEX remap takes time linear in the base whatever its code items, class data
/// or type lists overlap (a few-MB base with a filter-10 delta of a few bytes took minutes, with
/// a memory limit too; council round 16, Neon H1, Opus M1).
#[cfg(feature = "jvm")]
#[test]
fn dex_remaps_take_time_linear_in_the_base() {
    time_linear("overlapping code items", |units| (overlapping_code_items(64 * units, 128 * units), dex_delta()));
}

/// A container delta (FORMAT.md, container format) of new data `new_len` bytes long with the
/// scan flags `flags` and the pieces `(kind, plain text, own bytes)`, after no raw bytes.
#[cfg(feature = "containers")]
fn container_delta(flags: u64, new_len: usize, pieces: &[(u64, Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    let varint = |out: &mut Vec<u8>, mut v: u64| {
        while v >= 0x80 {
            out.push((v & 0x7f) as u8 | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    };
    let mut body = Vec::new();
    for (_, p, _) in pieces {
        body.extend_from_slice(p);
    }
    for (_, _, e) in pieces {
        body.extend_from_slice(e);
    }
    let mut delta = vec![0x40];
    for v in [flags, new_len as u64, pieces.len() as u64] {
        varint(&mut delta, v);
    }
    for (kind, p, e) in pieces {
        for v in [0, *kind, p.len() as u64, e.len() as u64] {
            varint(&mut delta, v);
        }
    }
    delta.extend_from_slice(&ndelta::encode_with(&b""[..], &body, ndelta::Options::level(1).check(false)));
    delta
}

/// 36 KiB of byte pairs summing to 254 (a sync point of GNU gzip's `--rsyncable` at every other
/// byte), none of the pairs of pairs repeating: deflate finds no match in it.
#[cfg(feature = "containers")]
fn rsync_pairs() -> Vec<u8> {
    let steps: Vec<usize> = (1..255).filter(|d| d % 3 != 0 && d % 5 != 0 && d % 17 != 0).collect();
    let mut a = 0;
    (0..18_432)
        .flat_map(|k| {
            a = (a + steps[k / 255]) % 255;
            [a as u8, 254 - a as u8]
        })
        .collect()
}

/// Plain text whose bytes sum to a GNU gzip `--rsyncable` sync point at every other byte (pairs
/// summing to 254, none repeating within 32 KiB), as a zlib stream piece of those settings: written
/// on several threads, each block's coding was planned, chosen and copied in tables, 50 times the
/// plain text (a 37 KiB delta asked for 50 GiB; council round 17, Neon H2). In linear memory now,
/// whatever the output limit leaves of it.
#[cfg(feature = "containers")]
#[test]
fn rsyncable_streams_of_tiny_blocks_rebuild_in_linear_memory() {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let plain = rsync_pairs().repeat(32);
    let delta = container_delta(8, plain.len() * 4, &[(3, plain, vec![0x04, 0x6a])]);
    for threads in [1, 4] {
        let (_, peak, _) = measured(|| ndelta::decode_with(&b""[..], &delta, ndelta::DecodeOptions::new().threads(threads)));
        assert!(peak <= 64 * delta.len() + (32 << 20), "{threads} threads: {peak} bytes held for a delta of {}", delta.len());
    }
}

/// `units` gzip headers each followed by a stored block of 10 bytes holding the next header, the
/// last cut short: each candidate's stream runs through all those after it and fails.
#[cfg(feature = "containers")]
fn chained_headers(units: usize) -> Vec<u8> {
    [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0, 0, 10, 0, 0xf5, 0xff].repeat(units)
}

/// The container scan of a base whose candidates are no stream takes time linear in it: each
/// inflated the rest of the base again from the next candidate (chained stored blocks: minutes for
/// a megabyte, with a memory limit too; council round 17, Neon M1), and gzip headers naming a file
/// without its NUL were each searched to the end.
#[cfg(feature = "containers")]
#[test]
fn container_scans_take_time_linear_in_the_base() {
    time_linear("gzip headers chained by stored blocks", |units| (chained_headers(256 * units), container_delta(8, 100, &[(3, vec![1; 64], vec![0x04, 0x6a])])));
    time_linear("gzip headers naming a file without a NUL", |units| ([0x1f, 0x8b, 8, 8].repeat(1024 * units), container_delta(8, 100, &[(3, vec![1; 64], vec![0x04, 0x6a])])));
}

/// A gzip member of `len` bytes of text (deflated as zlib does at its default level).
#[cfg(feature = "containers")]
fn gzip_text(len: usize) -> Vec<u8> {
    let mut x = 0x2545_f491_4f6c_dd1du64;
    let text: Vec<u8> = (0..len)
        .map(|k| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            if k % 4 == 0 { b' ' } else { b'a' + (x % 26) as u8 }
        })
        .collect();
    let mut gz = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3];
    gz.extend(ndelta_deflate::zlib::deflate(&text, ndelta_deflate::zlib::Settings::default()));
    gz.extend_from_slice(&[0; 8]);
    gz
}

/// Pieces of a container delta each following the same base stream (zlib's deflate following
/// it, a few bytes a piece) rebuild in time linear in the base and the delta: each inflated and
/// indexed the base stream again (a 500 KB delta against a real base took hours; council round
/// 17, Opus M1).
#[cfg(feature = "containers")]
#[test]
fn pieces_following_one_base_stream_take_time_linear_in_them() {
    time_linear("pieces following one stream", |units| {
        let settings = ndelta_deflate::zlib::Settings::default().to_bytes();
        let pieces: Vec<(u64, Vec<u8>, Vec<u8>)> = (0..4 * units).map(|_| (10, b"x".to_vec(), vec![0, settings[0], settings[1], 0])).collect();
        (gzip_text(units << 14), container_delta(8, 1 << 30, &pieces))
    });
}
