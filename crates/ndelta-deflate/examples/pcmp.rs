//! Research tool: `pcmp LIST [THREADS] [all]` for every deflate stream of the files in LIST
//! (`.deflate` files are one raw stream each) that no zlib recipe rebuilds (with `all`: every
//! stream): this crate's corrections against preflate-rs's (bytes, time to make,
//! time to rebuild), each rebuilt and compared. One line per stream, totals at the end.
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stdout, clippy::cast_precision_loss)]

use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use ndelta_deflate::inflate::inflate_tokens;

#[path = "shared/streams.rs"]
mod streams;

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let files: Vec<String> = std::fs::read_to_string(&a[0]).unwrap().lines().map(str::to_owned).collect();
    let threads: usize = a.get(1).map_or(3, |t| t.parse().unwrap());
    let all = a.get(2).is_some_and(|x| x == "all");
    let seen = Mutex::new(HashSet::new());
    let next = AtomicUsize::new(0);
    let totals = Mutex::new([0f64; 8]);
    std::panic::set_hook(Box::new(|_| {}));
    std::thread::scope(|sc| {
        for _ in 0..threads {
            sc.spawn(|| loop {
                let k = next.fetch_add(1, Ordering::Relaxed);
                let Some(path) = files.get(k) else { break };
                let Ok(data) = std::fs::read(path) else { continue };
                let found = if path.ends_with(".deflate") {
                    match inflate_tokens(&data, streams::LIMIT) {
                        Ok(t) => vec![streams::Found { kind: "raw", raw: data[..t.consumed].to_vec(), name: String::new(), hint: String::new() }],
                        Err(_) => Vec::new(),
                    }
                } else {
                    streams::streams(&data)
                };
                for s in found {
                    if !seen.lock().unwrap().insert(s.raw.clone()) {
                        continue;
                    }
                    let Ok(t) = inflate_tokens(&s.raw, streams::LIMIT) else { continue };
                    if !all && ndelta_deflate::zlib::find_recipe(&t, &s.raw).is_some() {
                        continue;
                    }
                    let t0 = Instant::now();
                    let ours = ndelta_deflate::correct::corrections_inflated(&t, &s.raw);
                    let enc = t0.elapsed().as_secs_f64();
                    let t0 = Instant::now();
                    let back = ours.as_ref().map(|c| ndelta_deflate::correct::rebuild(&t.plain, c));
                    let dec = t0.elapsed().as_secs_f64();
                    let ok = back.as_ref().is_some_and(|b| b.as_deref() == Ok(s.raw.as_slice()));
                    let config = preflate_rs::PreflateConfig { plain_text_limit: streams::LIMIT, ..Default::default() };
                    let t0 = Instant::now();
                    let pf = std::panic::catch_unwind(|| preflate_rs::preflate_whole_deflate_stream(&s.raw, &config)).ok().and_then(Result::ok);
                    let penc = t0.elapsed().as_secs_f64();
                    let (psize, pdec) = match &pf {
                        Some((r, _)) if r.compressed_size == s.raw.len() => {
                            let t0 = Instant::now();
                            let _ = std::panic::catch_unwind(|| preflate_rs::recreate_whole_deflate_stream(&t.plain, &r.corrections));
                            (Some(r.corrections.len()), t0.elapsed().as_secs_f64())
                        }
                        _ => (None, 0.0),
                    };
                    let osize = ours.as_ref().map(Vec::len);
                    {
                        let mut tt = totals.lock().unwrap();
                        tt[0] += 1.0;
                        tt[1] += s.raw.len() as f64;
                        if let (Some(o), true) = (osize, ok) { tt[2] += o as f64; tt[6] += 1.0; }
                        if let Some(p) = psize { tt[3] += p as f64; tt[7] += 1.0; }
                        tt[4] += dec;
                        tt[5] += pdec;
                    }
                    println!(
                        "{} {path} {:?} raw {} plain {} ours {:?} ok {ok} enc {enc:.3}s dec {dec:.3}s preflate {:?} enc {penc:.3}s dec {pdec:.3}s",
                        s.kind, s.name, s.raw.len(), t.plain.len(), osize, psize
                    );
                }
            });
        }
    });
    let t = totals.lock().unwrap();
    println!("TOTAL streams {} raw {} | ours {} bytes on {} streams, rebuild {:.2}s | preflate {} bytes on {} streams, rebuild {:.2}s", t[0], t[1], t[2], t[6], t[4], t[3], t[7], t[5]);
}
