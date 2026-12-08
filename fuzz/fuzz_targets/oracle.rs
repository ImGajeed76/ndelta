//! The memory contract of `ndelta::DecodeOptions::max_memory` as a fuzzing oracle: a counting
//! allocator, and the bound `M + T * W + E + O` a decode call's peak heap must stay within. Without
//! a memory limit, and for the encoder, a bound linear in the inputs; in every case no single
//! allocation of 2 GiB or more (what a `Vec` holds on 32-bit targets: this stands in for them on
//! 64-bit ones, C21).

#![allow(dead_code)] // each target uses some of these

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static LARGEST: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards to the system allocator, counting the bytes live (a reallocation as a move:
// the old block and the new one at once).
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LARGEST.fetch_max(layout.size(), Relaxed);
        PEAK.fetch_max(
            LIVE.fetch_add(layout.size(), Relaxed) + layout.size(),
            Relaxed,
        );
        // SAFETY: the caller's layout, unchanged.
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        LARGEST.fetch_max(layout.size(), Relaxed);
        PEAK.fetch_max(
            LIVE.fetch_add(layout.size(), Relaxed) + layout.size(),
            Relaxed,
        );
        // SAFETY: the caller's layout, unchanged.
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        // SAFETY: the caller's block and layout.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LARGEST.fetch_max(new_size, Relaxed);
        PEAK.fetch_max(LIVE.load(Relaxed) + new_size, Relaxed);
        if new_size >= layout.size() {
            LIVE.fetch_add(new_size - layout.size(), Relaxed);
        } else {
            LIVE.fetch_sub(layout.size() - new_size, Relaxed);
        }
        // SAFETY: the caller's block, layout and size.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// `W` with the context-mixing model (any delta may choose it).
const W: usize = 64 << 20;

/// The room a decoder makes for `len` bytes of output.
const fn room(len: usize) -> usize {
    let r = len.saturating_add(64);
    if r >= 1 << 20 {
        r.saturating_add(2 << 20)
    } else {
        r
    }
}

/// Runs `decode` on `threads` threads under `max_memory(m)`, asserting its peak heap within the
/// contract for a base of `base` bytes whose streams expand to `expanded`, a delta of `delta`
/// bytes and output room for `out` bytes (`T` counting archive entries' threads: twice less one).
pub fn within<R>(
    label: &str,
    (m, threads): (usize, usize),
    (base, expanded, delta, out): (usize, usize, usize, usize),
    decode: impl FnOnce() -> R,
) -> R {
    let (r, peak) = measured(label, decode);
    let most = m + (2 * threads - 1) * W + 3 * expanded + 33 * base + 64 * delta + room(out);
    assert!(
        peak <= most,
        "{label}: max_memory {m}, {threads} threads: peak {peak} > {most}"
    );
    r
}

/// Runs `decode` without a memory limit on `threads` threads, its output at most `out` bytes:
/// its peak heap within a bound linear in the base, the delta and the output (`E` and `O` of the
/// contract with the base and the delta's tables at twice their allowance, the base's streams
/// expanded at most 4 MiB times three, and each thread's `W`).
pub fn unlimited<R>(
    label: &str,
    threads: usize,
    (base, delta, out): (usize, usize, usize),
    decode: impl FnOnce() -> R,
) -> R {
    let (r, peak) = measured(label, decode);
    let most = (2 * threads - 1) * W + 3 * (4 << 20) + 66 * base + 128 * delta + 2 * room(out);
    assert!(
        peak <= most,
        "{label}: no memory limit, {threads} threads: peak {peak} > {most}"
    );
    r
}

/// Runs `encode` on `threads` threads for a base and a new version of these sizes: its peak heap
/// within a bound linear in them (an encoder has no memory limit to keep; its tables take tens
/// of bytes a byte of the inputs, and each thread's model up to `W`).
pub fn encoding<R>(
    label: &str,
    threads: usize,
    (base, new): (usize, usize),
    encode: impl FnOnce() -> R,
) -> R {
    let (r, peak) = measured(label, encode);
    let most = 2 * threads * W + 256 * (base + new);
    assert!(
        peak <= most,
        "{label}: {threads} threads: peak {peak} > {most} for {base} + {new} bytes"
    );
    r
}

/// The result of `f`, the most it held at once; no allocation it made of 2 GiB or more.
fn measured<R>(label: &str, f: impl FnOnce() -> R) -> (R, usize) {
    let before = LIVE.load(Relaxed);
    PEAK.store(before, Relaxed);
    LARGEST.store(0, Relaxed);
    let r = f();
    let largest = LARGEST.load(Relaxed);
    assert!(
        largest < 1 << 31,
        "{label}: one allocation of {largest} bytes, past what a 32-bit Vec holds"
    );
    (r, PEAK.load(Relaxed) - before)
}
