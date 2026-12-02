//! The stream decoders give back the parts of a delta they read into memory of their own once
//! read for the last time (`set_input_release`), and read none of them again: here the pages
//! really are given back (Linux: they read as zeros after), and every round trip still holds.
//! A test binary of its own: the function is set for the whole process.
//!
//! Fault injection: zeroing pages behind the decoder's `&[u8]` is what `set_input_release`
//! forbids a real hook (the command-line tool gives back only mapped delta files, which read
//! back unchanged); here it shows any read after the release.

#![cfg(target_os = "linux")]
#![cfg(feature = "std")]
#![allow(clippy::unwrap_used, unsafe_code)]

use std::sync::atomic::{AtomicUsize, Ordering};

static RELEASED: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" {
    fn madvise(addr: *mut core::ffi::c_void, len: usize, advice: core::ffi::c_int) -> core::ffi::c_int;
    fn sysconf(name: core::ffi::c_int) -> core::ffi::c_long;
}

/// The whole pages of `part` given back (`MADV_DONTNEED`), as the command-line tool does: pages
/// of the system's size (the kernel rounds the length up to them).
fn release(part: &[u8]) {
    // SAFETY: sysconf(_SC_PAGESIZE) only reads a system value.
    let page = usize::try_from(unsafe { sysconf(30) }).unwrap();
    assert!(page.is_power_of_two());
    let from = (part.as_ptr() as usize).next_multiple_of(page);
    let to = (part.as_ptr() as usize + part.len()) & !(page - 1);
    if to > from {
        RELEASED.fetch_add(to - from, Ordering::Relaxed);
        // SAFETY: whole pages inside `part`, which the decoder does not read again; the memory
        // is the stream decoder's own.
        unsafe {
            madvise(from as *mut core::ffi::c_void, to - from, 4);
        }
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

#[test]
#[allow(clippy::cast_possible_truncation)]
fn released_parts_are_not_read_again() {
    ndelta::set_input_release(release);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    // Compressed-looking data: a base, and a new version with small changes all through it (as
    // a rebuilt binary's) and fresh data of several literal blocks in the middle.
    let base: Vec<u8> = (0..1 << 20).map(|_| rng.next() as u8).collect();
    let mut new = base.clone();
    for at in (0..new.len()).step_by(61) {
        new[at] = new[at].wrapping_add(1);
    }
    let fresh: Vec<u8> = (0..600 << 10).map(|_| rng.next() as u8).collect();
    new.splice(400 << 10..400 << 10, fresh);
    for level in 0..=3 {
        let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(level));
        let mut out = Vec::new();
        ndelta::decode_stream(&base, &delta[..], &mut out, ndelta::DecodeOptions::default()).unwrap();
        assert!(out == new, "level {level}");
        // Deltas passed in memory are never given back.
        let before = RELEASED.load(Ordering::Relaxed);
        assert_eq!(ndelta::decode(&base, &delta).unwrap(), new, "level {level}");
        assert_eq!(RELEASED.load(Ordering::Relaxed), before, "level {level}");
    }
    assert!(RELEASED.load(Ordering::Relaxed) >= 256 << 10, "released {}", RELEASED.load(Ordering::Relaxed));
    // A delta in memory decoded where it is (`decode_mapped_mut`, as of a mapped
    // file): one stream, and segmented (5 MiB, more than two level 1 segments), on one thread
    // and several. Its pages are given back as it is decoded; it is not read after.
    let mut big_base: Vec<u8> = (0..5 << 20).map(|_| rng.next() as u8).collect();
    let mut big = big_base.clone();
    for at in (0..big.len()).step_by(97) {
        big[at] = big[at].wrapping_add(1);
    }
    let fresh: Vec<u8> = (0..1 << 20).map(|_| rng.next() as u8).collect();
    big.splice(2 << 20..2 << 20, fresh);
    for (base, new) in [(&mut base.clone(), &new), (&mut big_base, &big)] {
        for (level, threads) in [(1, 1), (1, 4), (2, 1)] {
            let delta = ndelta::encode_with(&base[..], new, ndelta::Options::level(level).threads(threads));
            let before = RELEASED.load(Ordering::Relaxed);
            let mut out = Vec::new();
            ndelta::decode_mapped_mut(base, &delta, &mut out, ndelta::DecodeOptions::default().threads(threads)).unwrap();
            assert!(&out == new, "level {level}, {threads} threads, {} bytes", new.len());
            assert!(RELEASED.load(Ordering::Relaxed) > before, "level {level}, {threads} threads, {} bytes", new.len());
        }
    }
}
