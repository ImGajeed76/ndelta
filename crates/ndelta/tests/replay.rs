//! The fuzz targets' seeds replayed as tests (C21): the inputs in `fuzz/corpus/` and
//! `fuzz/regress/` as deltas against a text base and against nothing, decoded with a memory limit,
//! without one (the output at most 16 MiB), and with no limit at all where they declare at most
//! that; as a base and a new version (the roundtrip seeds), encoded and decoded back. Under this
//! test's allocator: memory linear in the inputs and no single allocation of 2 GiB or more (what a
//! `Vec` holds on 32-bit targets). The i686 gate runs it in its profile with overflow checks: a
//! 32-bit replay of the seeds. `NDELTA_REPLAY` names more folders (the fuzzers' corpora, `:`
//! apart) for `seeds_of_the_folders_named_replay_within_memory` (`--ignored`).

#![cfg(feature = "std")]
#![allow(clippy::unwrap_used)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

struct CountingAlloc;

static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_BYTES: AtomicUsize = AtomicUsize::new(0);
static LARGEST: AtomicUsize = AtomicUsize::new(0);

fn record(live: usize, size: usize) {
    PEAK_BYTES.fetch_max(live, Ordering::Relaxed);
    LARGEST.fetch_max(size, Ordering::Relaxed);
}

// SAFETY: forwards directly to `System` while recording live, peak and largest bytes.
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(
            LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed) + layout.size(),
            layout.size(),
        );
        // SAFETY: delegated to System with identical layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: delegated to System with identical pointer and layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(
            LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed) + layout.size(),
            layout.size(),
        );
        // SAFETY: delegated to System with identical layout.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record(LIVE_BYTES.load(Ordering::Relaxed) + new_size, new_size);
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

/// One test at a time: the counts are the process's.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A thread's model and tables with the context-mixing coder (any delta may choose it).
const W: usize = 64 << 20;

/// What `f` returns, having held at most `most` bytes at once beyond what was held before and
/// made no allocation of 2 GiB or more.
fn within<R>(label: &str, most: usize, f: impl FnOnce() -> R) -> R {
    let baseline = LIVE_BYTES.load(Ordering::Relaxed);
    PEAK_BYTES.store(baseline, Ordering::Relaxed);
    LARGEST.store(0, Ordering::Relaxed);
    let r = f();
    let (peak, largest) = (
        PEAK_BYTES.load(Ordering::Relaxed).saturating_sub(baseline),
        LARGEST.load(Ordering::Relaxed),
    );
    assert!(
        largest < 1 << 31,
        "{label}: one allocation of {largest} bytes, past what a 32-bit Vec holds"
    );
    assert!(peak <= most, "{label}: {peak} bytes held, more than {most}");
    r
}

/// The bound of `fuzz/fuzz_targets/oracle.rs` without a memory limit, on one thread: `W`, the
/// base's streams expanded (at most 4 MiB here) three times, 66 bytes a base byte, 128 a delta
/// byte and twice the output's room.
const fn unlimited(base: usize, delta: usize, out: usize) -> usize {
    W + 3 * (4 << 20) + 66 * base + 128 * delta + 2 * (out + (2 << 20))
}

/// Decodes `delta` against `base` with a memory limit, without one (the output at most 16 MiB)
/// and, where it declares at most that, with none at all: within memory linear in them, those
/// that decode alike.
fn replay_delta(label: &str, base: &[u8], delta: &[u8]) {
    let out = 1 << 24;
    let limited = ndelta::DecodeOptions::default()
        .max_output(out)
        .max_memory(Some(32 << 20))
        .threads(1);
    let _ = within(
        label,
        unlimited(base.len(), delta.len(), out) + (32 << 20),
        || ndelta::decode_with(base, delta, limited),
    );
    let free = ndelta::DecodeOptions::default().max_output(out).threads(1);
    let r = within(label, unlimited(base.len(), delta.len(), out), || {
        ndelta::decode_with(base, delta, free)
    });
    if ndelta::decoded_len(base.len(), delta).is_ok_and(|len| len <= out) {
        let open = within(label, unlimited(base.len(), delta.len(), out), || {
            ndelta::decode_with(base, delta, ndelta::DecodeOptions::default().threads(1))
        });
        assert!(
            r.is_err() || open == r,
            "{label}: no limit and an output limit differ"
        );
    }
}

/// `data` split at its first byte's share into a base and a new version, encoded at the level it
/// picks within memory linear in them, decoded back.
fn replay_split(label: &str, data: &[u8]) {
    let Some((&split, rest)) = data.split_first() else {
        return;
    };
    let (base, new) = rest.split_at(usize::from(split) * rest.len() / 256);
    let level = split % 4;
    let delta = within(label, 2 * W + 256 * rest.len(), || {
        ndelta::encode_with(base, new, ndelta::Options::level(level).threads(1))
    });
    assert_eq!(
        ndelta::decode(base, &delta).unwrap(),
        new,
        "{label}: level {level}"
    );
}

/// The files of `dir` and the folders in it, by name.
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            out.extend(files(&p));
        } else {
            out.push(p);
        }
    }
    out
}

/// Every file of `dirs` replayed as a delta against a text base and against nothing, and those
/// of a `roundtrip` folder also as two versions; how many.
fn replay(dirs: &[PathBuf]) -> usize {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let pattern = b"fn main() { let x = 1; }\n";
    let text: Vec<u8> = pattern.iter().copied().cycle().take(4096).collect();
    let mut count = 0;
    for dir in dirs {
        for path in files(dir) {
            let data = std::fs::read(&path).unwrap();
            let label = path.display().to_string();
            replay_delta(&label, &text, &data);
            replay_delta(&label, b"", &data);
            if path.components().any(|c| c.as_os_str() == "roundtrip") && data.len() <= 1 << 16 {
                replay_split(&label, &data);
            }
            count += 1;
        }
    }
    count
}

fn packaged() -> bool {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("Cargo.toml.orig")
        .exists()
}

/// The seeds in the repository replay within memory linear in them (and, on 32-bit targets in
/// the gate's profile, with overflow checks).
#[test]
fn fuzz_seeds_replay_within_memory() {
    if packaged() {
        eprintln!(
            "skipping fuzz_seeds_replay_within_memory: fuzz/ is excluded from the packaged crate"
        );
        return;
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz");
    let count = replay(&[root.join("corpus"), root.join("regress")]);
    assert!(count > 50, "{count} seeds");
}

/// The folders `NDELTA_REPLAY` names (`:` apart), replayed as [`fuzz_seeds_replay_within_memory`]
/// does: the fuzzers' corpora, run alone (`--ignored`).
#[test]
#[ignore = "the folders NDELTA_REPLAY names: run alone"]
fn seeds_of_the_folders_named_replay_within_memory() {
    let dirs: Vec<PathBuf> = std::env::var("NDELTA_REPLAY")
        .expect("NDELTA_REPLAY")
        .split(':')
        .map(PathBuf::from)
        .collect();
    let count = replay(&dirs);
    eprintln!("{count} inputs replayed");
}
