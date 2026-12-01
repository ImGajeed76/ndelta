//! A `Chain` keeps each version it reads in memory its byte limit counts (`history_bytes`): not
//! the decoder's room for it, which for large outputs was 2 MiB more (for huge pages) than the
//! version (council round 2: Neon L3, Opus N8).

#![allow(clippy::unwrap_used, unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};

struct Counting;

/// Bytes allocated and not freed.
static LIVE: AtomicIsize = AtomicIsize::new(0);

#[allow(clippy::cast_possible_wrap)] // allocation sizes are at most `isize::MAX`
fn bytes(n: usize) -> isize {
    n as isize
}

// SAFETY: every call is passed to the system allocator unchanged; only the sizes are counted.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(bytes(layout.size()), Relaxed);
        // SAFETY: as the caller's contract.
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(bytes(layout.size()), Relaxed);
        // SAFETY: as the caller's contract.
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(bytes(layout.size()), Relaxed);
        // SAFETY: as the caller's contract.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LIVE.fetch_add(bytes(new_size) - bytes(layout.size()), Relaxed);
        // SAFETY: as the caller's contract.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

#[test]
fn kept_versions_hold_their_bytes_only() {
    let options = ndelta::Options::level(1).history_window(Some(8));
    // Five versions of 1.5 MiB, each a few changes from the one before.
    let mut version: Vec<u8> = (0..).flat_map(|k: u32| format!("row {k:07}: {}\n", k.wrapping_mul(7919) % 1013).into_bytes()).take(3 << 19).collect();
    let mut writer = ndelta::Chain::new(options);
    let mut deltas = Vec::new();
    for k in 0..5 {
        version[k * 1000..k * 1000 + 7].copy_from_slice(b"changed");
        deltas.push(writer.push(&version));
    }
    let decode = ndelta::DecodeOptions::new().threads(1);
    let mut reader = ndelta::Chain::new(options);
    reader.read_ref(&deltas[0], decode).unwrap();
    // From the second read on, the decoder's own memory is in place: each read adds the version.
    for delta in &deltas[1..] {
        let before = LIVE.load(Relaxed);
        let len = reader.read_ref(delta, decode).unwrap().len();
        let added = LIVE.load(Relaxed) - before;
        assert!(added <= bytes(len + len / 16), "{added} bytes held for a version of {len}");
    }
    assert_eq!(reader.len(), 5);
}
