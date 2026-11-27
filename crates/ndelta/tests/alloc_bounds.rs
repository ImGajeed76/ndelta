//! Dedicated single-test binary measuring exact heap allocations under `DecodeOptions::max_output`
//! without cross-test noise from parallel tests (release review 1 RB-2).

#![cfg(all(feature = "std", feature = "containers"))]
#![allow(clippy::unwrap_used)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

struct CountingAlloc;

static ALLOCATED_BYTES: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards directly to std::alloc::System while recording requested bytes.
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATED_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        // SAFETY: delegated to System with identical layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: delegated to System with identical pointer and layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCATED_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        // SAFETY: delegated to System with identical layout.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATED_BYTES.fetch_add(new_size, Ordering::Relaxed);
        // SAFETY: delegated to System with identical arguments.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

fn varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(u8::try_from(v & 0x7f).unwrap() | 0x80);
        v >>= 7;
    }
    out.push(u8::try_from(v).unwrap());
}

#[test]
fn container_max_output_bounds_heap_allocations() {
    // Path A: 18-byte container delta with small new_len and inner 128 MiB L0 delta (or forged
    // manifest plain/corrections lengths). Must reject with < 64 KiB allocated.
    let target = 128u64 << 20;
    let mut path_a_inner = vec![0x50];
    varint(&mut path_a_inner, target << 1);
    path_a_inner.extend_from_slice(&[0x00, 0x00, 0x03, 0x01]);

    for (flags, new_len, plain, corr) in [
        (8u64, 0u64, 0u64, 2u64),
        (8 | 128, 0, 0, 2),
        (8 | 128, 64, 0, 2),
        (8 | 128, 64, target, 2),
        (8 | 128, 64, 0, target),
    ] {
        let mut delta = vec![0x40];
        varint(&mut delta, flags);
        for v in [new_len, 1, 0, 3, plain, corr] {
            varint(&mut delta, v);
        }
        delta.extend_from_slice(&path_a_inner);
        let before = ALLOCATED_BYTES.load(Ordering::Relaxed);
        let r = ndelta::decode_with(b"", &delta, ndelta::DecodeOptions::default().max_output(64).threads(1));
        let used = ALLOCATED_BYTES.load(Ordering::Relaxed) - before;
        assert_eq!(r, Err(ndelta::Error::Corrupt), "flags={flags} new_len={new_len} plain={plain} corr={corr}");
        assert!(
            used < 64 << 10,
            "Path A allocated {used} bytes under max_output(64) for flags={flags} new_len={new_len} plain={plain} corr={corr}"
        );
    }

    // Path B: 64 zero-plain Kind::Corrected pieces emitting empty stored deflate blocks.
    // Unbounded rebuild allocated ~33.7 MiB; bounded rebuild + fail-fast budget stops at < 2 MiB.
    #[cfg(feature = "corrections")]
    {
        let pieces = 64usize;
        let corr = [1u8, 1, 0, 15, 15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let body = ndelta::encode_with(b"", &corr.repeat(pieces), ndelta::Options::level(1));
        let mut delta = vec![0x40, 16];
        varint(&mut delta, (2 * pieces) as u64);
        varint(&mut delta, pieces as u64);
        for _ in 0..pieces {
            delta.extend_from_slice(&[0, 5, 0]);
            varint(&mut delta, corr.len() as u64);
        }
        delta.extend_from_slice(&body);
        for threads in [1, 2] {
            let before = ALLOCATED_BYTES.load(Ordering::Relaxed);
            let r = ndelta::decode_with(b"", &delta, ndelta::DecodeOptions::default().max_output(2 * pieces).threads(threads));
            let used = ALLOCATED_BYTES.load(Ordering::Relaxed) - before;
            assert_eq!(r, Err(ndelta::Error::Corrupt));
            assert!(
                used < 2 << 20,
                "Path B (threads={threads}) allocated {used} bytes under max_output({})",
                2 * pieces
            );
        }
    }
}
