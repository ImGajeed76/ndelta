//! Research tool: `scan LIST OUT.jsonl [THREADS]`. Finds the deflate streams of the files in
//! LIST (gzip members, zip entries, PNG IDAT, PDF streams, as ndelta's container layer does)
//! and for each distinct one which zlib setting rebuilds it exactly, or else how many bytes
//! of corrections preflate-rs needs. One JSON line per stream.
#![allow(clippy::unwrap_used, clippy::many_single_char_names, clippy::doc_markdown, missing_docs, clippy::print_stdout, clippy::too_many_lines)]

use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use ndelta_deflate::inflate::{Coding, inflate_tokens};
use ndelta_deflate::zlib::{Settings, Strategy};

#[path = "shared/streams.rs"]
mod streams;
use streams::{LIMIT, streams};

fn hash(d: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in d {
        h = (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
    }
    h ^ d.len() as u64
}

/// The zlib setting that rebuilds `raw`, how many were tried, and notes on why none could.
fn analyse(raw: &[u8]) -> (Option<Settings>, usize, String, Vec<u8>) {
    let Ok(s) = inflate_tokens(raw, LIMIT) else { return (None, 0, "inflate failed".into(), Vec::new()) };
    let blocks = &s.blocks;
    let mut note = String::new();
    let kinds: Vec<&str> = blocks
        .iter()
        .map(|b| match b.coding {
            Coding::Stored { .. } => "s",
            Coding::Fixed => "f",
            Coding::Dynamic(_) => "d",
        })
        .collect();
    let max_dist = s.tokens.iter().map(|t| match *t {
        ndelta_deflate::inflate::Token::Copy { dist, .. } => usize::from(dist),
        ndelta_deflate::inflate::Token::Literal(_) => 0,
    }).max().unwrap_or(0);
    let first = &blocks[0];
    let first_syms = first.tokens.len();
    let mems: Vec<u8> = if kinds.iter().all(|&k| k == "s") {
        let _ = write!(note, "stored");
        Vec::new()
    } else if !first.last && kinds[0] != "s" {
        (1..=9u8).filter(|&m| (1usize << (m + 6)) - 1 == first_syms).collect()
    } else {
        (1..=9u8).filter(|&m| (1usize << (m + 6)) > first_syms).collect()
    };
    if mems.is_empty() && note.is_empty() {
        let _ = write!(note, "first block {first_syms} symbols");
    }
    if let Some(r) = ndelta_deflate::zlib::find_recipe(&s, raw) {
        if let Some(c) = r.chunks {
            let _ = write!(note, "pieces of {} dictionary {}", c.size, c.dictionary);
        }
        return (Some(r.settings), 1, note, s.plain.into_owned());
    }
    let tried = 0;
    let _ = mems;
    let _ = write!(note, " blocks={} kinds={} maxdist={max_dist} first={first_syms}", blocks.len(), kinds.iter().take(4).copied().collect::<String>());
    (None, tried, note, s.plain.into_owned())
}

fn preflate_size(raw: &[u8]) -> Option<usize> {
    let config = preflate_rs::PreflateConfig { plain_text_limit: LIMIT, ..Default::default() };
    let r = std::panic::catch_unwind(|| preflate_rs::preflate_whole_deflate_stream(raw, &config)).ok()?.ok()?;
    (r.0.compressed_size == raw.len()).then_some(r.0.corrections.len())
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let files: Vec<String> = std::fs::read_to_string(&a[0]).unwrap().lines().map(str::to_owned).collect();
    let out = Mutex::new(std::fs::File::create(&a[1]).unwrap());
    let threads: usize = a.get(2).map_or(3, |t| t.parse().unwrap());
    let seen = Mutex::new(HashSet::new());
    let next = AtomicUsize::new(0);
    std::panic::set_hook(Box::new(|_| {}));
    std::thread::scope(|sc| {
        for _ in 0..threads {
            sc.spawn(|| {
                loop {
                    let k = next.fetch_add(1, Ordering::Relaxed);
                    let Some(path) = files.get(k) else { break };
                    let Ok(d) = std::fs::read(path) else { continue };
                    for f in streams(&d) {
                        let h = hash(&f.raw);
                        if !seen.lock().unwrap().insert(h) {
                            let line = format!("{{\"path\":{:?},\"dup\":\"{h:x}\",\"kind\":\"{}\",\"raw\":{}}}\n", path, f.kind, f.raw.len());
                            out.lock().unwrap().write_all(line.as_bytes()).unwrap();
                            continue;
                        }
                        let t0 = std::time::Instant::now();
                        let (set, tried, note, plain) = analyse(&f.raw);
                        let secs = t0.elapsed().as_secs_f64();
                        let pre = if set.is_none() { preflate_size(&f.raw) } else { None };
                        let set = set.map_or("null".to_owned(), |s| {
                            format!("[{},{},{},{}]", s.level, s.mem_level, s.window_bits, Strategy::ALL.iter().position(|&x| x == s.strategy).unwrap())
                        });
                        let pre = pre.map_or("null".to_owned(), |p| p.to_string());
                        let line = format!(
                            "{{\"hash\":\"{h:x}\",\"path\":{:?},\"kind\":\"{}\",\"name\":{:?},\"hint\":{:?},\"raw\":{},\"plain\":{},\"setting\":{set},\"tried\":{tried},\"secs\":{secs:.3},\"preflate\":{pre},\"note\":{:?}}}\n",
                            path, f.kind, f.name, f.hint, f.raw.len(), plain.len(), note
                        );
                        out.lock().unwrap().write_all(line.as_bytes()).unwrap();
                    }
                }
            });
        }
    });
}
