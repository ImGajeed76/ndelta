//! `Chain::read_ref` keeps the decoded version without copying it: it allocates at least the
//! version's length less than `Chain::read`, which returns a copy.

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
fn read_ref_does_not_copy_the_version() {
    let options = ndelta::Options::level(1);
    let base: Vec<u8> = (0..).flat_map(|k: u32| format!("row {k:07}\n").into_bytes()).take(4 << 20).collect();
    let mut new = base.clone();
    new.splice(100..100, b"changed".iter().copied());
    let mut writer = ndelta::Chain::new(options);
    let deltas = [writer.push(&base), writer.push(&new)];
    let decode = ndelta::DecodeOptions::new().threads(1);
    let allocated = |by_ref: bool| {
        let mut reader = ndelta::Chain::new(options);
        let before = ALLOCATED.load(Relaxed);
        for (delta, version) in deltas.iter().zip([&base, &new]) {
            if by_ref {
                assert!(reader.read_ref(delta, decode).unwrap() == &version[..], "read_ref");
            } else {
                assert!(reader.read(delta, decode).unwrap() == *version, "read");
            }
        }
        ALLOCATED.load(Relaxed) - before
    };
    let (copied, kept) = (allocated(false), allocated(true));
    assert!(copied >= kept + base.len() + new.len(), "read {copied} B, read_ref {kept} B");
}
