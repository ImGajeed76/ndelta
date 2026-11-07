//! Many small decodes in one process, as a version store reads them: every delta of a list
//! decoded in turn, `ROUNDS` times, by the plain functions or by one reused `Decoder`;
//! allocations counted over the decodes, and the most bytes held at once (inputs included), every
//! output checked.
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

thread_local! {
    static INSIDE: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

fn note(size: usize) {
    ALLOCS.fetch_add(1, Relaxed);
    BYTES.fetch_add(size, Relaxed);
    PEAK.fetch_max(LIVE.fetch_add(size, Relaxed) + size, Relaxed);
    if size >= BIG.load(Relaxed) && !INSIDE.with(|i| i.replace(true)) {
        eprintln!("ALLOC {size}\n{}", std::backtrace::Backtrace::force_capture());
        INSIDE.with(|i| i.set(false));
    }
}

// SAFETY: forwards to the system allocator, counting.
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        // SAFETY: as the caller's contract.
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        // SAFETY: as the caller's contract.
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        LIVE.fetch_sub(layout.size(), Relaxed);
        note(size);
        // SAFETY: as the caller's contract.
        unsafe { System.realloc(ptr, layout, size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        // SAFETY: as the caller's contract.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn main() {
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
