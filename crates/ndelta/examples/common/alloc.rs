//! The examples' counting allocator: allocations and bytes counted, the most bytes held at once
//! (inputs included), allocations of at least `BIG` bytes printed with a backtrace (env `BIG`,
//! from `start` on). With `PEAKAT=<bytes>`, also what was held at the peak: every allocation of
//! at least that many bytes then live, with where it was made (`PEAKFRAMES` frames of the
//! crates', 6), and the bytes in smaller ones. Read with a release build (line tables).

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

struct Counting;
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);
/// Bytes allocated and not yet freed, and the most there were.
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static BIG: AtomicUsize = AtomicUsize::new(usize::MAX);

/// Live allocations of at least `PEAKAT` bytes: address, size, index of their backtrace; and
/// a copy of them taken at the peak, with the bytes then held in smaller ones.
type Tracked = Vec<(usize, usize, usize)>;
static TRACKED: std::sync::Mutex<Tracked> = std::sync::Mutex::new(Vec::new());
static AT_PEAK: std::sync::Mutex<(Tracked, usize)> = std::sync::Mutex::new((Vec::new(), 0));
static TRACES: std::sync::Mutex<Vec<std::backtrace::Backtrace>> = std::sync::Mutex::new(Vec::new());
static PEAKAT: AtomicUsize = AtomicUsize::new(usize::MAX);

thread_local! {
    static INSIDE: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

fn note(size: usize) {
    ALLOCS.fetch_add(1, Relaxed);
    BYTES.fetch_add(size, Relaxed);
    let live = LIVE.fetch_add(size, Relaxed) + size;
    if PEAK.fetch_max(live, Relaxed) < live && PEAKAT.load(Relaxed) != usize::MAX && !INSIDE.with(|i| i.replace(true)) {
        let tracked = TRACKED.lock().unwrap();
        let mut at = AT_PEAK.lock().unwrap();
        at.0.clone_from(&tracked);
        at.1 = live - tracked.iter().map(|t| t.1).sum::<usize>();
        INSIDE.with(|i| i.set(false));
    }
    if size >= BIG.load(Relaxed) && !INSIDE.with(|i| i.replace(true)) {
        eprintln!("ALLOC {size}\n{}", std::backtrace::Backtrace::force_capture());
        INSIDE.with(|i| i.set(false));
    }
}

// SAFETY: forwards to the system allocator, counting.
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: as the caller's contract.
        let p = unsafe { System.alloc(layout) };
        track(p, layout.size());
        note(layout.size());
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: as the caller's contract.
        let p = unsafe { System.alloc_zeroed(layout) };
        track(p, layout.size());
        note(layout.size());
        p
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        LIVE.fetch_sub(layout.size(), Relaxed);
        untrack(ptr);
        // SAFETY: as the caller's contract.
        let p = unsafe { System.realloc(ptr, layout, size) };
        track(p, size);
        note(size);
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        untrack(ptr);
        // SAFETY: as the caller's contract.
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn track(p: *mut u8, size: usize) {
    if size >= PEAKAT.load(Relaxed) && !INSIDE.with(|i| i.replace(true)) {
        let trace = std::backtrace::Backtrace::force_capture();
        let mut traces = TRACES.lock().unwrap();
        traces.push(trace);
        let k = traces.len() - 1;
        drop(traces);
        TRACKED.lock().unwrap().push((p as usize, size, k));
        INSIDE.with(|i| i.set(false));
    }
}

fn untrack(p: *mut u8) {
    if PEAKAT.load(Relaxed) != usize::MAX && !INSIDE.with(|i| i.replace(true)) {
        let mut tracked = TRACKED.lock().unwrap();
        if let Some(k) = tracked.iter().position(|t| t.0 == p as usize) {
            tracked.swap_remove(k);
        }
        drop(tracked);
        INSIDE.with(|i| i.set(false));
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Reads `PEAKAT`: call first, before the inputs are read.
pub(crate) fn peak_at_from_env() {
    if let Ok(b) = std::env::var("PEAKAT") {
        PEAKAT.store(b.parse().unwrap(), Relaxed);
    }
}

/// Starts counting (and `BIG`): the allocations and bytes so far.
pub(crate) fn start() -> (usize, usize) {
    if let Ok(b) = std::env::var("BIG") {
        BIG.store(b.parse().unwrap(), Relaxed);
    }
    (ALLOCS.load(Relaxed), BYTES.load(Relaxed))
}

/// Stops `BIG`: the allocations and bytes since `start`'s, the most bytes held at once and
/// the bytes held now.
pub(crate) fn stop((a0, b0): (usize, usize)) -> (usize, usize, usize, usize) {
    BIG.store(usize::MAX, Relaxed);
    (ALLOCS.load(Relaxed) - a0, BYTES.load(Relaxed) - b0, PEAK.load(Relaxed), LIVE.load(Relaxed))
}

/// With `PEAKAT`, prints what was held at the peak, largest first, each with the frames of
/// `crates` (innermost first, methods and inlined ones too) where it was made.
pub(crate) fn print_peak(crates: &[&str]) {
    if PEAKAT.swap(usize::MAX, Relaxed) == usize::MAX {
        return;
    }
    let (mut held, small) = AT_PEAK.lock().unwrap().clone();
    held.sort_unstable_by_key(|t| core::cmp::Reverse(t.1));
    println!("at the peak: {small} B in smaller allocations");
    let traces = TRACES.lock().unwrap();
    for (_, size, k) in held {
        // The crates' own frames, innermost first, each with where it is in the source.
        let trace = traces[k].to_string();
        let mut lines = trace.lines().peekable();
        let mut frames = Vec::new();
        while let Some(l) = lines.next() {
            // "  3: name" for a frame, "      name" for one inlined into it, "at file" after each.
            let l = l.trim();
            let name = l.split_once(": ").filter(|x| x.0.bytes().all(|b| b.is_ascii_digit())).map_or(l, |x| x.1);
            if l.starts_with("at ") || !crates.iter().any(|c| name.trim_start_matches('<').starts_with(c)) || name.split("::").nth(1) == Some("alloc") {
                continue;
            }
            let at = lines.peek().and_then(|n| n.trim().strip_prefix("at ")).and_then(|a| a.rsplit('/').next());
            frames.push(at.map_or_else(|| name.to_owned(), |a| format!("{name} ({a})")));
        }
        frames.truncate(std::env::var("PEAKFRAMES").map_or(6, |f| f.parse().unwrap()));
        println!("{size:>12} {}", frames.join(" < "));
    }
}
