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

const LIMIT: usize = 256 << 20;

struct Found {
    kind: &'static str,
    raw: Vec<u8>,
    name: String,
    hint: String,
}

fn u16_at(d: &[u8], i: usize) -> usize {
    usize::from(d[i]) | usize::from(d[i + 1]) << 8
}

fn zlib_header(cmf: u8, flg: u8) -> bool {
    (u16::from(cmf) << 8 | u16::from(flg)) % 31 == 0 && cmf & 15 == 8 && cmf >> 4 <= 7 && flg & 0x20 == 0
}

fn find_all(d: &[u8], pat: &[u8], from: usize) -> Option<usize> {
    d.get(from..)?.windows(pat.len()).position(|w| w == pat).map(|p| p + from)
}

fn streams(d: &[u8]) -> Vec<Found> {
    let mut out = Vec::new();
    let sigs: [&[u8]; 4] = [b"\x1f\x8b\x08", b"PK\x03\x04", b"IDAT", b"stream"];
    let mut next: Vec<Option<usize>> = sigs.iter().map(|s| find_all(d, s, 0)).collect();
    let mut i = 0;
    loop {
        for (n, s) in next.iter_mut().zip(sigs) {
            if n.is_some_and(|p| p < i) {
                *n = find_all(d, s, i);
            }
        }
        let Some(at) = next.iter().flatten().min().copied() else { break };
        i = at;
        let rest = &d[i..];
        let mut advance = 1;
        if rest.starts_with(b"IDAT") && i >= 4 {
            let mut p = i - 4;
            let mut joined = Vec::new();
            let mut chunks = 0;
            while d.get(p + 4..p + 8) == Some(b"IDAT") {
                let n = u32::from_be_bytes(d[p..p + 4].try_into().unwrap()) as usize;
                let Some(c) = d.get(p + 8..p + 8 + n) else { break };
                joined.extend_from_slice(c);
                chunks += 1;
                p += 12 + n;
            }
            if joined.len() > 6 && zlib_header(joined[0], joined[1])
                && let Ok(s) = ndelta_deflate::inflate::inflate(&joined[2..], LIMIT)
                && s.consumed + 6 == joined.len()
            {
                out.push(Found {
                    kind: "png",
                    hint: format!("hdr={:02x}{:02x} chunks={chunks}", joined[0], joined[1]),
                    raw: joined[2..2 + s.consumed].to_vec(),
                    name: String::new(),
                });
                advance = p.saturating_sub(i).max(1);
            }
        } else if rest.starts_with(b"stream") {
            let mut p = 6;
            if rest.get(p) == Some(&b'\r') {
                p += 1;
            }
            if rest.get(p) == Some(&b'\n') && rest.len() > p + 3 && zlib_header(rest[p + 1], rest[p + 2])
                && let Ok(s) = ndelta_deflate::inflate::inflate(&rest[p + 3..], LIMIT)
                && s.consumed >= 32
            {
                out.push(Found {
                    kind: "pdf",
                    hint: format!("hdr={:02x}{:02x}", rest[p + 1], rest[p + 2]),
                    raw: rest[p + 3..p + 3 + s.consumed].to_vec(),
                    name: String::new(),
                });
                advance = p + 3 + s.consumed;
            }
        } else {
            let (start, kind, name, hint) = if rest.starts_with(b"PK\x03\x04") {
                if rest.len() < 30 || u16_at(rest, 8) != 8 {
                    (None, "zip", String::new(), String::new())
                } else {
                    let nl = u16_at(rest, 26);
                    let name = String::from_utf8_lossy(&rest[30..(30 + nl).min(rest.len())]).into_owned();
                    let hint = format!("ver={} flags={:x}", u16_at(rest, 4), u16_at(rest, 6));
                    (Some(30 + nl + u16_at(rest, 28)), "zip", name, hint)
                }
            } else {
                let mut p = 10;
                let ok = rest.len() >= 18 && rest[3] & 0xe0 == 0;
                if ok {
                    let fl = rest[3];
                    if fl & 4 != 0 {
                        p += 2 + u16_at(rest, p);
                    }
                    for f in [8u8, 16] {
                        if fl & f != 0 {
                            p += rest.get(p..).and_then(|r| r.iter().position(|&b| b == 0)).map_or(rest.len(), |z| z + 1);
                        }
                    }
                    if fl & 2 != 0 {
                        p += 2;
                    }
                }
                let hint = if ok { format!("xfl={} os={}", rest[8], rest[9]) } else { String::new() };
                (ok.then_some(p), "gzip", String::new(), hint)
            };
            if let Some(st) = start.filter(|&s| s < rest.len())
                && let Ok(s) = ndelta_deflate::inflate::inflate(&rest[st..], LIMIT)
                && s.consumed >= 32
            {
                out.push(Found { kind, raw: rest[st..st + s.consumed].to_vec(), name, hint });
                advance = st + s.consumed;
            }
        }
        i += advance;
    }
    out
}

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
    let found = ndelta_deflate::zlib::find_inflated(&s, raw);
    if found.is_some() {
        return (found, 1, note, s.plain);
    }
    let tried = 0;
    let _ = mems;
    let _ = write!(note, " blocks={} kinds={} maxdist={max_dist} first={first_syms}", blocks.len(), kinds.iter().take(4).copied().collect::<String>());
    (None, tried, note, s.plain)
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
