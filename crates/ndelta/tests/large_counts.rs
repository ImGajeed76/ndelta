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

/// A container delta (skip flag, nothing to rebuild, one manifest entry) whose skip list (form
/// 0, a byte each) keeps `count` candidates one apart: two flips an entry.
#[cfg(feature = "containers")]
fn skip_list(count: usize) -> Vec<u8> {
    let mut delta = head(&[0x40], &[256, 0, 1, 0]);
    delta.extend_from_slice(&[1, 0, 0]);
    varint(&mut delta, (count as u64) << 1);
    delta.resize(delta.len() + count, 1);
    delta
}

/// A segmented core delta of `count` archive entries of 5 bytes, each one byte of an empty
/// segmented entry (the layer check walks them all).
fn archive_entries(count: usize) -> Vec<u8> {
    repeated(&[0x0a, 0x10], &[0x00, 0x06, 0x01, 0x02, 0x00], count)
}

/// A valid level-0 delta against `[0, 0]` of `2 * pairs + 2` zero bytes in `pairs + 2`
/// operations of at most 2 bytes: a copy at the cursor, `pairs - 1` copies of 2 bytes back at
/// the base's start, and one of a byte that goes on to the end.
fn level0_copies(pairs: usize) -> Vec<u8> {
    let mut delta = head(&[0x50], &[(2 * pairs as u64) << 1]);
    delta.push(0x05);
    let ops = delta.len();
    delta.resize(ops + 2 * (pairs - 1), 0);
    for op in delta[ops..].as_chunks_mut::<2>().0 {
        op.copy_from_slice(&[0x06, 0x03]);
    }
    delta.extend_from_slice(&[0x02, 0x03]);
    delta
}

/// A DEX of its header alone (no tables, no classes).
#[cfg(feature = "jvm")]
fn empty_dex() -> Vec<u8> {
    let mut dex = vec![0u8; 0x70];
    dex[..8].copy_from_slice(b"dex\n035\0");
    dex
}

/// A filter-10 delta against [`empty_dex`]: empty ID maps and `count` offset runs of two zero
/// varints (the runs' count from the delta), then a level-0 delta.
#[cfg(feature = "jvm")]
fn dex_runs(count: usize) -> Vec<u8> {
    let mut maps = vec![0u8; 5];
    varint(&mut maps, count as u64);
    maps.resize(maps.len() + 2 * count, 0);
    let mut delta = head(&[0x20], &[10, maps.len() as u64]);
    delta.extend_from_slice(&maps);
    delta.extend_from_slice(&[0x50, 0]);
    delta
}

/// The headers of a delta's layers are read within what a `Vec` holds, the delta's skip list,
/// archive entries, level-0 operations and DEX offset runs (council round 15): the same results
/// on every target as their full-size forms on 32-bit targets (`round15`).
#[test]
fn round15_headers_read_as_their_full_size_forms() {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let tight = ndelta::DecodeOptions::default().max_output(0).max_memory(Some(1024));
    #[cfg(feature = "containers")]
    {
        let delta = skip_list(1000);
        assert_eq!(ndelta::decoded_len(0, &delta), Ok(0));
        assert!(ndelta::inspect(0, &delta).is_ok());
        assert_eq!(ndelta::decode_with(b"", &delta, tight), Err(ndelta::Error::Corrupt));
    }
    let delta = archive_entries(1000);
    assert_eq!(ndelta::decoded_len(0, &delta), Ok(0));
    assert!(ndelta::inspect(0, &delta).is_ok());
    let mut wrapped = vec![0x20, 0x0e, 0x00];
    wrapped.extend_from_slice(&delta);
    assert_eq!(ndelta::decode_with(b"", &wrapped, tight), Err(ndelta::Error::Corrupt));
    let delta = level0_copies(1000);
    let options = ndelta::DecodeOptions::default().threads(2);
    assert_eq!(ndelta::decode_with(&[0, 0], &delta, options), Ok(vec![0; 2002]));
    #[cfg(feature = "jvm")]
    assert_eq!(ndelta::decode_with(&empty_dex(), &dex_runs(1000), options), Err(ndelta::Error::Corrupt));
}

/// On 32-bit targets: the headers of [`round15_headers_read_as_their_full_size_forms`] at the
/// sizes that grew their tables past what a `Vec` holds and panicked with "capacity overflow"
/// (council round 15), before any limit was checked.
#[cfg(target_pointer_width = "32")]
mod round15 {
    use super::*;

    /// 2^27 skip-list entries in 128 MiB, two flips each (4 bytes a flip, doubled: 2 GiB):
    /// read within the room made for them, in the header walk and in the decode under limits
    /// (Sol M1, Neon M1).
    #[cfg(feature = "containers")]
    #[test]
    fn skip_lists() {
        let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let delta = skip_list(1 << 27);
        assert_eq!(ndelta::decoded_len(0, &delta), Ok(0));
        assert!(ndelta::inspect(0, &delta).is_ok());
        let tight = ndelta::DecodeOptions::default().max_output(0).max_memory(Some(1024));
        assert_eq!(ndelta::decode_with(b"", &delta, tight), Err(ndelta::Error::Corrupt));
    }

    /// 2^27 + 1 archive entries of 5 bytes (640 MiB; 8 bytes an entry, doubled: 2 GiB): the
    /// layer check walks them without a list, also under limits inside filter 14 (Neon M2).
    #[test]
    fn archive_entries() {
        let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut delta = vec![0x20, 0x0e, 0x00];
        delta.extend_from_slice(&super::archive_entries((1 << 27) + 1));
        let tight = ndelta::DecodeOptions::default().max_output(0).max_memory(Some(1024));
        assert_eq!(ndelta::decode_with(b"", &delta, tight), Err(ndelta::Error::Corrupt));
        let delta = &delta[3..];
        assert_eq!(ndelta::decoded_len(0, delta), Ok(0));
        assert!(ndelta::inspect(0, delta).is_ok());
    }

    /// A valid level-0 delta of 128 MiB in 2^26 + 1 operations (16 bytes each, doubled: 2
    /// GiB), decoded on two threads: on one where its operations cannot be held (Neon M3).
    #[test]
    fn level0_operations() {
        let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let delta = level0_copies(1 << 26);
        let options = ndelta::DecodeOptions::default().threads(2);
        let out = ndelta::decode_with(&[0, 0], &delta, options).unwrap();
        assert!(out.len() == (1 << 27) + 2 && out.iter().all(|&b| b == 0));
    }

    /// 2^27 + 1 DEX offset runs of 2 bytes (8 bytes each, doubled: 2 GiB) in 256 MiB: room for
    /// what the bytes left can hold (Sol M2, Neon L1).
    #[cfg(feature = "jvm")]
    #[test]
    fn dex_offset_runs() {
        let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let options = ndelta::DecodeOptions::default().threads(1);
        assert_eq!(ndelta::decode_with(&empty_dex(), &dex_runs((1 << 27) + 1), options), Err(ndelta::Error::Corrupt));
    }
}
