//! Research tool: `followall BASE NEW`: every deflate stream of NEW that differs from its base
//! counterpart (zip entries by name, other streams by order) and whose settings zlib's deflate
//! finds, followed (`zlib::follow_tokens`, one thread) against a full rebuild: per stream and
//! in total the plain bytes, the bytes following deflated, its exceptions and their bytes, and
//! the times (best of REPS, default 3) of the base's tokens, its index, following with the
//! blocks written, and the full deflate. Streams without lazy settings or deflated in pieces
//! are counted apart (`other`).
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stdout, clippy::cast_precision_loss, clippy::many_single_char_names)]

use std::collections::HashMap;
use std::time::Instant;

use ndelta_deflate::inflate::{inflate_packed, inflate_tokens};
use ndelta_deflate::zlib::{Following, deflate_following, deflate_recipe, find_recipe, follow_tokens};

#[path = "shared/streams.rs"]
mod streams;
use streams::{LIMIT, streams};

fn serial<'a>(n: usize, f: &(dyn Fn(usize) -> ndelta_deflate::zlib::Piece<'a> + Sync)) -> Vec<ndelta_deflate::zlib::Piece<'a>> {
    (0..n).map(f).collect()
}

fn best<T>(f: impl Fn() -> T) -> (T, f64) {
    let mut t = f64::MAX;
    let mut out = None;
    let reps = std::env::var("REPS").ok().and_then(|v| v.parse().ok()).unwrap_or(3);
    for _ in 0..reps {
        let s = Instant::now();
        out = Some(f());
        t = t.min(s.elapsed().as_secs_f64());
    }
    (out.unwrap(), t)
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let verbose = std::env::var_os("VERBOSE").is_some();
    let base = std::fs::read(&a[0]).unwrap();
    let new = std::fs::read(&a[1]).unwrap();
    let bs = streams(&base);
    let ns = streams(&new);
    let mut by_name: HashMap<String, usize> = HashMap::new();
    for (k, s) in bs.iter().enumerate() {
        by_name.entry(format!("{}:{}", s.kind, s.name)).or_insert(k);
    }
    let mut order = HashMap::new();
    // Streams, plain, deflated, exceptions, their bytes; other streams and plain; no counterpart.
    let mut n = [0usize; 9];
    let mut t = [0f64; 4];
    for s in &ns {
        let idx = order.entry(s.kind).or_insert(0usize);
        let k = if s.kind == "zip" { by_name.get(&format!("zip:{}", s.name)).copied() } else { Some(*idx) };
        *idx += 1;
        let Some(b) = k.and_then(|k| bs.get(k)) else {
            n[7] += 1;
            n[8] += inflate_tokens(&s.raw, LIMIT).map_or(0, |t| t.plain.len());
            continue;
        };
        if b.raw == s.raw {
            continue;
        }
        let (Ok(tb), Ok(tn)) = (inflate_tokens(&b.raw, LIMIT), inflate_tokens(&s.raw, LIMIT)) else { continue };
        let recipe = find_recipe(&tn, &s.raw);
        let Some(settings) = recipe.filter(|r| r.chunks.is_none() && r.settings.level >= 4).map(|r| r.settings) else {
            n[5] += 1;
            n[6] += tn.plain.len();
            if verbose {
                println!("{} {:?} plain {} other {:?}", s.kind, s.name, tn.plain.len(), recipe);
            }
            continue;
        };
        let (packed, t_inflate) = best(|| inflate_packed(&b.raw, LIMIT).unwrap());
        let (following, t_index) = best(|| Following::new(&tb.plain, packed.clone()).unwrap());
        let Some(enc) = follow_tokens(&tn.plain, settings, &following, Some(&tn), &[], serial) else { continue };
        let (out, t_follow) = best(|| deflate_following(&tn.plain, settings, (&following, &enc.exceptions), (1, true, usize::MAX), serial).unwrap());
        assert!(out == s.raw, "following gives the stream");
        let (_, t_full) = best(|| deflate_recipe(&tn.plain, recipe.unwrap()));
        let mut last = 0u32;
        let xbytes: usize = enc
            .exceptions
            .iter()
            .map(|&e| {
                let g = e - last;
                last = e;
                if g < 128 { 1 } else if g < 16384 { 2 } else if g < (1 << 21) { 3 } else { 4 }
            })
            .sum();
        for (x, v) in n.iter_mut().zip([1, tn.plain.len(), enc.deflated, enc.exceptions.len(), xbytes]) {
            *x += v;
        }
        for (x, v) in t.iter_mut().zip([t_inflate, t_index, t_follow, t_full]) {
            *x += v;
        }
        if verbose {
            println!(
                "{} {:?} level {} plain {} deflated {} exceptions {} ({} B) inflate {:.6} index {:.6} follow {:.6} full {:.6}",
                s.kind, s.name, settings.level, tn.plain.len(), enc.deflated, enc.exceptions.len(), xbytes, t_inflate, t_index, t_follow, t_full
            );
        }
    }
    println!(
        "TOTAL streams {} plain {} deflated {} exceptions {} xbytes {} other {} otherplain {} nobase {} nobaseplain {} inflate {:.6} index {:.6} follow {:.6} full {:.6}",
        n[0], n[1], n[2], n[3], n[4], n[5], n[6], n[7], n[8], t[0], t[1], t[2], t[3]
    );
}
