//! Many small encodes in one process, as a repacker or backup makes them: every pair of a list
//! (or every version of each history after the versions before it) encoded in turn, `ROUNDS`
//! times, by the plain functions or by one reused `Encoder`; allocations counted over the
//! encodes. `check` encodes each both ways and compares the deltas. Env `FREED`: one 8 MB
//! buffer dropped first.
//!
//! Usage: encloop pairs <list: lines "base<TAB>delta<TAB>new"> <level> <mode>
//!        encloop history <list: lines "dir n", versions dir/v0..> <level> <mode>
//!        encloop many <list as history> <level> <mode>: every later version after v0 (one base,
//!        many new versions; env `MANY`: only the first that many)
//! with <mode> plain|reuse|check|load

#![allow(clippy::print_stdout, clippy::unwrap_used, clippy::cast_precision_loss)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

struct Counting;
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);
/// Allocations of at least this many bytes are printed with a backtrace (env `BIG`), once counting starts.
static BIG: AtomicUsize = AtomicUsize::new(usize::MAX);

thread_local! {
    static INSIDE: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

fn note(size: usize) {
    ALLOCS.fetch_add(1, Relaxed);
    BYTES.fetch_add(size, Relaxed);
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
        note(size);
        // SAFETY: as the caller's contract.
        unsafe { System.realloc(ptr, layout, size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: as the caller's contract.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// One encode: the plain function's delta (`None`) or the encoder's into the buffer given.
type Code<'a> = dyn Fn(&mut ndelta::Encoder, Option<&mut Vec<u8>>) -> Vec<u8> + 'a;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let list = std::fs::read_to_string(&args[1]).unwrap();
    let options = ndelta::Options::level(args[2].parse().unwrap()).threads(1);
    let mode = args[3].as_str();
    let rounds: usize = std::env::var("ROUNDS").map_or(1, |r| r.parse().unwrap());
    let mut encoder = ndelta::Encoder::new();

    let mut out = Vec::new();
    let (mut n, mut bytes) = (0usize, 0usize);
    // FNV-1a over the deltas, to compare binaries.
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    // `code(encoder, None)` is the plain function's delta, `code(encoder, Some(out))` the
    // encoder's into `out`.
    let mut one = |code: &Code, encoder: &mut ndelta::Encoder, new: &[u8]| {
        match mode {
            "plain" => out = code(encoder, None),
            "reuse" => {
                code(encoder, Some(&mut out));
            }
            "check" => {
                let plain = code(encoder, None);
                code(encoder, Some(&mut out));
                assert!(plain == out, "deltas differ");
            }
            _ => return,
        }
        for &b in &out {
            hash = (hash ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
        }
        n += 1;
        bytes += new.len();
    };
    if args[0] == "pairs" {
        let cases: Vec<[Vec<u8>; 2]> = list
            .lines()
            .map(|l| {
                let p: Vec<&str> = l.split('\t').collect();
                [std::fs::read(p[0]).unwrap(), std::fs::read(p[2]).unwrap()]
            })
            .collect();
        let (a0, b0) = start();
        for _ in 0..rounds {
            for [base, new] in &cases {
                let call = |encoder: &mut ndelta::Encoder, into: Option<&mut Vec<u8>>| match into {
                    None => ndelta::encode_with(&base[..], new, options),
                    Some(into) => {
                        encoder.encode_into(&base[..], new, options, into).unwrap();
                        Vec::new()
                    }
                };
                one(&call, &mut encoder, new);
            }
        }
        report(n, bytes, a0, b0);
        println!("deltas hash {hash:016x}");
    } else if args[0] == "many" {
        let chains = read_chains(&list);
        let targets: usize = std::env::var("MANY").map_or(usize::MAX, |t| t.parse().unwrap());
        let (a0, b0) = start();
        for _ in 0..rounds {
            for versions in &chains {
                let base = &versions[0];
                for new in versions[1..].iter().take(targets) {
                    let call = |encoder: &mut ndelta::Encoder, into: Option<&mut Vec<u8>>| match into {
                        None => ndelta::encode_with(&base[..], new, options),
                        Some(into) => {
                            encoder.encode_into(&base[..], new, options, into).unwrap();
                            Vec::new()
                        }
                    };
                    one(&call, &mut encoder, new);
                }
            }
        }
        report(n, bytes, a0, b0);
        println!("deltas hash {hash:016x}");
    } else {
        let chains = read_chains(&list);
        let (a0, b0) = start();
        for _ in 0..rounds {
            for versions in &chains {
                for k in 1..versions.len() {
                    let history: Vec<ndelta::Version> = versions[..k].iter().map(|v| ndelta::Version::Data(v)).collect();
                    let new = &versions[k];
                    let call = |encoder: &mut ndelta::Encoder, into: Option<&mut Vec<u8>>| match into {
                        None => ndelta::encode_with(&history[..], new, options).unwrap(),
                        Some(into) => {
                            encoder.encode_into(&history[..], new, options, into).unwrap();
                            Vec::new()
                        }
                    };
                    one(&call, &mut encoder, new);
                }
            }
        }
        report(n, bytes, a0, b0);
        println!("deltas hash {hash:016x}");
    }
}

/// The versions of each history of a list (lines "dir n", versions dir/v0..).
fn read_chains(list: &str) -> Vec<Vec<Vec<u8>>> {
    list.lines()
        .map(|l| {
            let (dir, count) = l.rsplit_once(' ').unwrap();
            let count: usize = count.trim().parse().unwrap();
            (0..count).map(|k| std::fs::read(format!("{dir}/v{k}")).unwrap()).collect()
        })
        .collect()
}

fn start() -> (usize, usize) {
    // `FREED`: as a program that has read and dropped a large file (glibc then serves blocks
    // up to that size from its heap instead of mapping each afresh).
    if std::env::var_os("FREED").is_some() {
        drop(std::hint::black_box(vec![1u8; 8 << 20]));
    }
    if let Ok(b) = std::env::var("BIG") {
        BIG.store(b.parse().unwrap(), Relaxed);
    }
    (ALLOCS.load(Relaxed), BYTES.load(Relaxed))
}

fn report(n: usize, bytes: usize, a0: usize, b0: usize) {
    BIG.store(usize::MAX, Relaxed);
    let (a, b) = (ALLOCS.load(Relaxed) - a0, BYTES.load(Relaxed) - b0);
    println!(
        "{n} encodes, {bytes} B in; {a} allocations ({:.1} per encode), {b} B allocated ({:.0} per encode)",
        a as f64 / n.max(1) as f64,
        b as f64 / n.max(1) as f64
    );
}
