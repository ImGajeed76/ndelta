//! The memory writing a stream of given tokens takes on one thread (A10 U-1): its blocks
//! written as they are found, no table of them kept, counted by an allocator that moves every
//! block it grows.

#![allow(clippy::unwrap_used)]

use ndelta_deflate::inflate::Token;
use ndelta_deflate::zlib::{Settings, Tool, write_tokens};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards to `System`, counting the bytes live.
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        PEAK.fetch_max(LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size(), Ordering::Relaxed);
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
        PEAK.fetch_max(LIVE.load(Ordering::Relaxed) + new_size, Ordering::Relaxed);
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

/// GNU gzip `--rsyncable` ends a block at every sync point: over 2 MiB of zeros given as
/// literals, one after every symbol past the first 4 KiB. Written on one thread, the stream
/// (growing: three times its length) and a block's state are all it takes.
#[test]
fn rsyncable_blocks_written_on_one_thread_keep_no_table() {
    let n = 2 << 20;
    let plain = vec![0u8; n];
    let tokens = vec![Token::Literal(0); n];
    let s = Settings { level: 6, mem_level: 9, window_bits: 15, tool: Tool::GzipRsyncable, ..Settings::default() };
    let base = LIVE.load(Ordering::Relaxed);
    PEAK.store(base, Ordering::Relaxed);
    let stream = write_tokens(&plain, s, &tokens, true, |count, f| (0..count).map(f).collect());
    let peak = PEAK.load(Ordering::Relaxed) - base;
    let most = 3 * stream.len() + (1 << 20);
    eprintln!("U-1 rsyncable blocks of one symbol: {} bytes: peak {peak}, at most {most}", stream.len());
    assert!(peak <= most, "U-1: peak {peak} > {most}");
    assert_eq!(write_tokens(&plain, s, &tokens, false, |count, f| (0..count).map(f).collect()), stream);
}
