//! The decoder's memory on crafted bases and deltas stays within a bound linear in them, with no
//! memory limit set (`max_memory` unset, the default: what `decode` and the CLI do): the most held
//! at once and the largest single allocation, counted by this test's allocator (the second stands
//! in for 32-bit targets on 64-bit ones). Slopes: inputs of a unit repeated 16, 128 and 1,024
//! times, whose memory must grow no faster than they do (an oracle for amplification that needs
//! no large input; the encoder's is `encoder_memory.rs`). Council round 16, Neon §3.4: there was
//! none for the decoder, and a font base transformed to 600 times its bytes (H2).

#![cfg(feature = "std")]
// The units need their layers' features: without them, the measures are not used.
#![cfg_attr(not(feature = "fonts"), allow(dead_code))]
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
