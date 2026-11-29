//! The memory [`ndelta_xz::encode_threads`] takes on one thread: at most
//! [`ndelta_xz::encode_memory`] besides a stream of at most `limit` bytes, which grows to three
//! times that at most while it is moved (A10 E-8, E-9), counted by an allocator that moves every
//! block it grows.

#![allow(clippy::unwrap_used)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn peak_at(live: usize) {
    PEAK.fetch_max(live, Ordering::Relaxed);
}

// SAFETY: forwards to `System`, counting the bytes live.
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        peak_at(LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size());
        // SAFETY: as given.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: as given.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // Moved: the old block and the new one, then the new one.
        peak_at(LIVE.load(Ordering::Relaxed) + new_size);
        if new_size >= layout.size() {
            LIVE.fetch_add(new_size - layout.size(), Ordering::Relaxed);
        } else {
            LIVE.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
        }
        // SAFETY: as given.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// Encodes `plain` with `params` on one thread under `limit`, checking the peak against
/// `encode_memory` and three times the limit; returns the stream.
fn encoded_within(label: &str, plain: &[u8], params: ndelta_xz::Params, limit: usize) -> Option<Vec<u8>> {
    let base = LIVE.load(Ordering::Relaxed);
    PEAK.store(base, Ordering::Relaxed);
    let out = ndelta_xz::encode_threads(plain, params, (1, usize::MAX), limit);
    let peak = PEAK.load(Ordering::Relaxed) - base;
    let most = ndelta_xz::encode_memory(plain.len(), params, limit) + 3 * limit + (64 << 10);
    eprintln!("{label}: limit {limit}: peak {peak}, stated {most}, {:?}", out.as_ref().map(Vec::len));
    assert!(peak <= most, "{label}: limit {limit}: peak {peak} > {most}");
    out
}

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// E-8: blocks of 8 MiB of incompressible bytes, the second past the limit: given up on before
/// it is appended, the LZMA2 data made in room for all of it.
#[test]
fn encoding_blocks_past_the_limit_takes_the_memory_it_states() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut x = 0x9e37_79b9_7f4a_7c15_u64;
    let noise: Vec<u8> = (0..16 << 20)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()[0]
        })
        .collect();
    let params = ndelta_xz::Params { level: 0, extreme: false, check: ndelta_xz::checks::CRC32, block_size: 8 << 20 };
    assert_eq!(encoded_within("E-8 two 8 MiB blocks", &noise, params, (8 << 20) + 4096), None);
    let whole = encoded_within("E-8 two 8 MiB blocks (room)", &noise, params, 20 << 20).unwrap();
    assert_eq!(ndelta_xz::decode(&whole, noise.len()).map(|d| d.1), Some(noise));
}

/// E-9: blocks of one byte, an index record each, reserved at once.
#[test]
fn encoding_blocks_of_one_byte_takes_the_memory_it_states() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let zeros = vec![0u8; (1 << 20) + 16];
    let params = ndelta_xz::Params { level: 0, extreme: false, check: ndelta_xz::checks::NONE, block_size: 1 };
    let stream = ndelta_xz::encode(&zeros, params).unwrap();
    assert_eq!(encoded_within("E-9 blocks of 1 byte", &zeros, params, stream.len()), Some(stream.clone()));
    assert_eq!(encoded_within("E-9 blocks of 1 byte (half)", &zeros, params, stream.len() / 2), None);
}
