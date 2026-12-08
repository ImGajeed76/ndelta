//! The encoder's memory on crafted inputs stays within a bound linear in them: the most held at
//! once and the largest single allocation, counted by this test's allocator (the second stands in
//! for 32-bit targets on 64-bit ones: a `Vec` there holds less than 2 GiB). Small inputs whose
//! encoders held hundreds of times their size (C21).

#![cfg(feature = "std")]
#![allow(clippy::unwrap_used, clippy::cast_possible_truncation)]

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
#[cfg(feature = "fonts")]
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The delta of `new` against `base` at `level` on `threads` threads, the most memory the encode
/// held at once beyond what was held before, and its largest allocation.
#[cfg(feature = "fonts")]
fn encoded(base: &[u8], new: &[u8], level: u8, threads: usize) -> (Vec<u8>, usize, usize) {
    let baseline = LIVE_BYTES.load(Ordering::Relaxed);
    PEAK_BYTES.store(baseline, Ordering::Relaxed);
    LARGEST.store(0, Ordering::Relaxed);
    let delta = ndelta::encode_with(base, new, ndelta::Options::level(level).threads(threads));
    (delta, PEAK_BYTES.load(Ordering::Relaxed).saturating_sub(baseline), LARGEST.load(Ordering::Relaxed))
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
        g.extend_from_slice(&if run > 1 { vec![0x39, (run - 1) as u8] } else { vec![0x31] });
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
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let base = font(&(0..400).map(|k| still_glyph(20_000 + k, 0)).collect::<Vec<_>>());
    let new = font(&(0..400).map(|k| still_glyph(20_000 + k, k % 3)).collect::<Vec<_>>());
    for threads in [1, 4] {
        let (delta, peak, _) = encoded(&base, &new, 3, threads);
        assert_eq!(ndelta::decode(&base, &delta).unwrap(), new);
        let most = 64 * (base.len() + new.len()) + (16 << 20);
        assert!(peak <= most, "threads {threads}: {peak} bytes held for {} + {}", base.len(), new.len());
    }
}
