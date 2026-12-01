//! `ndelta::inspect` allocates no display text (council round 2: Sol 3, Neon L1): a history
//! layer of many references costs it their list, not a string per reference.

#![allow(clippy::unwrap_used, unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

struct Counting;

static ALLOCATED: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is passed to the system allocator unchanged; only the sizes are counted.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATED.fetch_add(layout.size(), Relaxed);
        // SAFETY: as the caller's contract.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: as the caller's contract.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATED.fetch_add(new_size, Relaxed);
        // SAFETY: as the caller's contract.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

#[test]
fn inspect_formats_nothing() {
    // A history layer naming the 10,000 versions before (gaps of 0: 1, 2, ..., 10,000 back), then
    // a core header (size difference 0, separated layout).
    let refs = 10_000usize;
    let mut delta = vec![0x08, 0x90, 0x4e];
    delta.extend(std::iter::repeat_n(0u8, refs));
    delta.push(0x06);
    let before = ALLOCATED.load(Relaxed);
    let info = ndelta::inspect(0, &delta).unwrap();
    let allocated = ALLOCATED.load(Relaxed) - before;
    assert_eq!((info.versions_needed, info.output_len), (refs, None));
    // The list of references (a word each), read by the grammar check and the walk, and the
    // grammar walk's stack; text for each reference took several times that.
    assert!(allocated <= 2 * refs * size_of::<usize>() + 4096, "{allocated} bytes allocated");
}
