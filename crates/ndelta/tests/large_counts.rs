//! Counts a delta declares (base64 runs, history selectors, level 0 segments, a container's
//! manifest, filter 5's maps) reserve room for what the bytes left can hold, within what a
//! `Vec` holds: on 32-bit targets a count up to the delta's length, 4-16 bytes an entry, asked
//! for more than that and panicked with "capacity overflow" (council round 14, Neon L4). On
//! every target the room stays within the `64` bytes a delta byte that
//! `DecodeOptions::max_memory` leaves out of its budget.

#![cfg(feature = "std")]
#![allow(clippy::unwrap_used, clippy::cast_possible_truncation)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

struct CountingAlloc;

static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_BYTES: AtomicUsize = AtomicUsize::new(0);

fn record_live(live: usize) {
    PEAK_BYTES.fetch_max(live, Ordering::Relaxed);
}

// SAFETY: forwards directly to `System` while recording live and peak bytes.
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_live(LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed) + layout.size());
        // SAFETY: delegated to System with identical layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: delegated to System with identical pointer and layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_live(LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed) + layout.size());
        // SAFETY: delegated to System with identical layout.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // Counted as an allocator that moves the block: the old one and the new one, then the
        // new one alone.
        record_live(LIVE_BYTES.load(Ordering::Relaxed) + new_size);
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

/// One test at a time: the 32-bit ones hold up to 1.3 GB, and more address space.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8 & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// `head` (a layer byte and varints) followed by zero bytes to `len` bytes in all.
fn crafted(head: &[u8], len: usize) -> Vec<u8> {
    let mut delta = vec![0u8; len];
    delta[..head.len()].copy_from_slice(head);
    delta
}

fn head(first: &[u8], values: &[u64]) -> Vec<u8> {
    let mut out = first.to_vec();
    for &v in values {
        varint(&mut out, v);
    }
    out
}

/// `delta` repeating `entry` `count` times after `head`.
fn repeated(head: &[u8], entry: &[u8], count: usize) -> Vec<u8> {
    let mut delta = Vec::with_capacity(head.len() + entry.len() * count);
    delta.extend_from_slice(head);
    for _ in 0..count {
        delta.extend_from_slice(entry);
    }
    delta
}

/// The result of decoding `delta` against nothing (with `max_memory` if given), and the most
/// memory it held at once.
fn decoded(delta: &[u8], max_memory: Option<usize>) -> (Result<usize, ndelta::Error>, usize) {
    let options = ndelta::DecodeOptions::default().max_memory(max_memory).threads(1);
    let baseline = LIVE_BYTES.load(Ordering::Relaxed);
    PEAK_BYTES.store(baseline, Ordering::Relaxed);
    let r = ndelta::decode_with(b"", delta, options).map(|d| d.len());
    (r, PEAK_BYTES.load(Ordering::Relaxed).saturating_sub(baseline))
}

/// Crafted deltas of 1 MiB declaring as many entries as their bytes can name (or more) fail as
/// before, holding at most 64 bytes a delta byte beside a memory limit of 64 KiB, and without
/// one.
#[test]
fn declared_counts_are_held_within_64_bytes_a_delta_byte() {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let len = 1 << 20;
    #[allow(unused_mut)]
    let mut cases = vec![
        // base64: no output, runs as many as bytes, each empty run corrupt.
        ("base64 runs", crafted(&head(&[0x70], &[0, 1 << 40]), len), ndelta::Error::Corrupt),
        // history: a selector a byte, all of them (versions 1 to 2^20 back).
        ("history selectors", crafted(&head(&[0x08], &[len as u64 - 4]), len), ndelta::Error::NeedsEarlier(len - 4)),
        // level 0 in segments: as many as bytes, each 2 bytes at least (with a limit their table
        // is taken from it first: too large).
        ("segments", crafted(&head(&[0x60], &[0, len as u64 - 8]), len), ndelta::Error::Truncated),
    ];
    #[cfg(feature = "containers")]
    {
        // A container's manifest (zlib scan), as many entries as bytes, each 4 at least.
        cases.push(("container manifest", repeated(&head(&[0x40], &[8, 0, len as u64]), &[0, 3, 0, 0], len / 4 - 2), ndelta::Error::Truncated));
        // Filter 5's maps, as many as bytes, each 3 at least.
        cases.push(("class maps", repeated(&head(&[0x20, 5], &[len as u64]), &[0, 1, 0], len / 3 - 2), ndelta::Error::Truncated));
    }
    for (name, delta, error) in cases {
        for max_memory in [None, Some(64 << 10)] {
            let (r, peak) = decoded(&delta, max_memory);
            let error = if name == "segments" && max_memory.is_some() { ndelta::Error::TooLarge } else { error };
            assert_eq!(r, Err(error), "{name} {max_memory:?}");
            assert!(peak <= 64 * delta.len(), "{name} {max_memory:?}: {peak} bytes held");
        }
    }
}

/// On 32-bit targets: a delta's declared runs, selectors, segments, manifest entries and maps
/// past what a `Vec` holds. Each crafted delta is zero bytes after its header (pages the
/// system maps as needed) where that is what it declares, else written.
#[cfg(target_pointer_width = "32")]
mod past_a_vec {
    use super::*;

    /// 2^27 base64 runs in 128 MiB (16 bytes a run asked for 2 GiB): the first run is corrupt.
    #[test]
    fn base64_runs() {
        let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let delta = crafted(&head(&[0x70], &[0, 1 << 27]), (128 << 20) + 16);
        assert_eq!(decoded(&delta, None).0, Err(ndelta::Error::Corrupt));
    }

    /// 2^29 history selectors in 512 MiB (4 bytes each: 2 GiB) cannot be held: too large.
    #[test]
    fn history_selectors() {
        let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let delta = crafted(&head(&[0x08], &[1 << 29]), (512 << 20) + 16);
        assert_eq!(decoded(&delta, None).0, Err(ndelta::Error::TooLarge));
    }

    /// 2^28 segments declared in 256 MiB (8 bytes each: 2 GiB): room for the 2^27 the bytes
    /// can hold (1 GiB), which end before the count does.
    #[test]
    fn segment_tables() {
        let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let delta = crafted(&head(&[0x60], &[0, 1 << 28]), (256 << 20) + 16);
        assert_eq!(decoded(&delta, None).0, Err(ndelta::Error::Truncated));
    }

    /// 2^27 segments of one byte each, all declared (1 GiB of table): their places, 16 bytes
    /// each (2 GiB), cannot be held: too large.
    #[test]
    fn segment_places() {
        let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let delta = repeated(&head(&[0x60], &[1 << 28, 1 << 27]), &[1, 0], 1 << 27);
        assert_eq!(decoded(&delta, None).0, Err(ndelta::Error::TooLarge));
    }

    /// 2^26 + 1 manifest entries of 4 bytes (16 bytes each, doubled: 2 GiB): held, then the
    /// delta ends.
    #[cfg(feature = "containers")]
    #[test]
    fn container_manifests() {
        let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = (1 << 26) + 1;
        let delta = repeated(&head(&[0x40], &[8, 0, count as u64]), &[0, 3, 0, 0], count);
        assert_eq!(decoded(&delta, None).0, Err(ndelta::Error::Truncated));
    }

    /// 77 M manifest entries of 4 bytes (1.2 GiB held) before an empty inner delta: their pieces,
    /// 28 bytes each (2.1 GiB), cannot be held: too large.
    #[cfg(feature = "containers")]
    #[test]
    fn container_pieces() {
        let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = 77 << 20;
        let mut delta = repeated(&head(&[0x40], &[8, 0, count as u64]), &[0, 3, 0, 0], count);
        delta.extend_from_slice(&[0x50, 0]);
        assert_eq!(decoded(&delta, None).0, Err(ndelta::Error::TooLarge));
    }

    /// 2^26 + 1 class maps of 3 bytes (16 bytes each, doubled: 2 GiB): held, then the delta
    /// ends.
    #[cfg(feature = "containers")]
    #[test]
    fn class_maps() {
        let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = (1 << 26) + 1;
        let delta = repeated(&head(&[0x20, 5], &[count as u64]), &[0, 1, 0], count);
        assert_eq!(decoded(&delta, None).0, Err(ndelta::Error::Truncated));
    }
}
