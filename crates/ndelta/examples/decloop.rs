//! Many small decodes in one process, as a version store reads them: every delta of a list
//! decoded in turn, `ROUNDS` times, by the plain functions or by one reused `Decoder`;
//! allocations counted over the decodes, and the most bytes held at once (inputs included), every
//! output checked. With `PEAKAT=<bytes>`, also what was held at the peak: every allocation of at
//! least that many bytes then live, with where it was made, and the bytes in smaller ones.
//!
//! Usage: decloop pairs <list: lines "base delta new"> plain|reuse|load
//!        decloop history <list: lines "dir n"> plain|reuse|load (dir/d0.. dir/d<n-1> written by
//!        `decloop chain <dir of v0..> <out dir> [level]`; each read rebuilds the last version)

#![allow(clippy::print_stdout, clippy::unwrap_used, clippy::cast_precision_loss)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

struct Counting;
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);
/// Bytes allocated and not yet freed, and the most there were.
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
/// Allocations of at least this many bytes are printed with a backtrace (env `BIG`), once counting starts.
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

fn main() {
    if let Ok(b) = std::env::var("PEAKAT") {
        PEAKAT.store(b.parse().unwrap(), Relaxed);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args[0] == "chain" {
        return chain(&args[1], &args[2], args.get(3).map_or(3, |l| l.parse().unwrap()));
    }
    let list = std::fs::read_to_string(&args[1]).unwrap();
    let mode = args[2].as_str();
    let rounds: usize = std::env::var("ROUNDS").map_or(1, |r| r.parse().unwrap());
    let mut decoder = ndelta::Decoder::new();
    let mut out = Vec::new();
    let (mut n, mut bytes) = (0usize, 0usize);
    if args[0] == "pairs" {
        let cases: Vec<[Vec<u8>; 3]> = list
            .lines()
            .map(|l| {
                let p: Vec<&str> = l.split('\t').collect();
                [std::fs::read(p[0]).unwrap(), std::fs::read(p[1]).unwrap(), std::fs::read(p[2]).unwrap()]
            })
            .collect();
        let (a0, b0) = start();
        for _ in 0..rounds {
            for [base, delta, new] in &cases {
                match mode {
                    "plain" => out = ndelta::decode(&base[..], delta).unwrap(),
                    "reuse" => decoder.decode_into(&base[..], delta, usize::MAX, &mut out).unwrap(),
                    _ => continue,
                }
                assert!(out == *new, "wrong output");
                n += 1;
                bytes += new.len();
            }
        }
        report(n, bytes, a0, b0);
    } else {
        let chains: Vec<(Vec<Vec<u8>>, Vec<u8>)> = list
            .lines()
            .map(|l| {
                let (dir, count) = l.rsplit_once(' ').unwrap();
                let count: usize = count.trim().parse().unwrap();
                let deltas = (0..count).map(|k| std::fs::read(format!("{dir}/d{k}")).unwrap()).collect();
                (deltas, std::fs::read(format!("{dir}/last")).unwrap())
            })
            .collect();
        let (a0, b0) = start();
        for _ in 0..rounds {
            for (deltas, last) in &chains {
                let (delta, before) = deltas.split_last().unwrap();
                let history: Vec<ndelta::Version> = before.iter().map(|d| ndelta::Version::Delta(d)).collect();
                match mode {
                    "plain" => out = ndelta::decode(&history[..], delta).unwrap(),
                    "reuse" => decoder.decode_into(&history[..], delta, usize::MAX, &mut out).unwrap(),
                    _ => continue,
                }
                assert!(out == *last, "wrong output");
                n += deltas.len();
                bytes += last.len();
            }
        }
        report(n, bytes, a0, b0);
    }
}

fn start() -> (usize, usize) {
    if let Ok(b) = std::env::var("BIG") {
        BIG.store(b.parse().unwrap(), Relaxed);
    }

    (ALLOCS.load(Relaxed), BYTES.load(Relaxed))
}

fn report(n: usize, bytes: usize, a0: usize, b0: usize) {
    BIG.store(usize::MAX, Relaxed);
    let (a, b) = (ALLOCS.load(Relaxed) - a0, BYTES.load(Relaxed) - b0);
    println!(
        "{n} decodes, {bytes} B out; {a} allocations ({:.1} per decode), {b} B allocated ({:.0} per decode), at most {} B held",
        a as f64 / n.max(1) as f64,
        b as f64 / n.max(1) as f64,
        PEAK.load(Relaxed)
    );
    if PEAKAT.swap(usize::MAX, Relaxed) == usize::MAX {
        return;
    }
    let (mut held, small) = AT_PEAK.lock().unwrap().clone();
    held.sort_unstable_by_key(|t| core::cmp::Reverse(t.1));
    println!("at the peak: {small} B in smaller allocations");
    let traces = TRACES.lock().unwrap();
    for (_, size, k) in held {
        // The crate's own frames, innermost first.
        let trace = traces[k].to_string();
        let frames: Vec<&str> = trace
            .lines()
            .filter(|l| l.contains(": ndelta") || l.contains(": decloop"))
            .map(|l| l.split_once(": ").map_or(l, |x| x.1))
            .take(6)
            .collect();
        println!("{size:>12} {}", frames.join(" < "));
    }
}

/// Writes the deltas of the versions `v0..` in `dir` as `Chain::push` makes them to `out/d0..`,
/// and the last version to `out/last`; prints "out n".
fn chain(dir: &str, out: &str, level: u8) {
    let mut chain = ndelta::Chain::new(ndelta::Options::level(level));
    std::fs::create_dir_all(out).unwrap();
    let mut k = 0;
    let mut last = Vec::new();
    while let Ok(v) = std::fs::read(format!("{dir}/v{k}")) {
        std::fs::write(format!("{out}/d{k}"), chain.push(&v)).unwrap();
        last = v;
        k += 1;
    }
    std::fs::write(format!("{out}/last"), last).unwrap();
    println!("{out} {k}");
}
