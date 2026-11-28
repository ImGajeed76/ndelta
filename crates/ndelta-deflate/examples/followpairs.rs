//! Research tool: `followpairs LIST`: LIST has lines `BASE.gz NEW.gz`; for each, following the
//! base's stream (as `follow`) against a full rebuild, all on one thread: plain bytes, the share
//! deflated, exceptions, and the times (best of 3) of inflating the base's tokens, its index,
//! following plus writing, and the full deflate; the match candidates (hash chain steps) following
//! tried and a full deflate tries.
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stdout, clippy::cast_precision_loss)]

#[path = "shared/streams.rs"]
mod streams;

use std::time::Instant;

use ndelta_deflate::inflate::{inflate_packed, inflate_tokens};
use ndelta_deflate::zlib::{Following, deflate, deflate_following, find_recipe};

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
    let list = std::fs::read_to_string(std::env::args().nth(1).unwrap()).unwrap();
    let only_follow = std::env::var_os("ONLY_FOLLOW").is_some();
    for line in list.lines() {
        let mut it = line.split_whitespace();
        let (Some(b), Some(n)) = (it.next(), it.next()) else { continue };
        let base_raw = streams::streams(&std::fs::read(b).unwrap()).into_iter().next().unwrap().raw;
        let base_plain = inflate_tokens(&base_raw, streams::LIMIT).unwrap().plain;
        let s = streams::streams(&std::fs::read(n).unwrap()).into_iter().next().unwrap();
        let t = inflate_tokens(&s.raw, streams::LIMIT).unwrap();
        let Some(recipe) = find_recipe(&t, &s.raw) else {
            println!("{n} norecipe");
            continue;
        };
        let settings = recipe.settings;
        let (packed, t_inflate) = best(|| inflate_packed(&base_raw, streams::LIMIT).unwrap());
        let (base, t_index) = best(|| Following::new(&base_plain, packed.clone()).unwrap());
        let Some(enc) = ndelta_deflate::zlib::follow_tokens(&t.plain, settings, &base, Some(&t), &[], serial) else {
            println!("{n} differs");
            continue;
        };
        let dec = ndelta_deflate::zlib::follow_tokens(&t.plain, settings, &base, None, &enc.exceptions, serial).unwrap();
        let (out, t_all) = best(|| deflate_following(&t.plain, settings, (&base, &enc.exceptions), (1, true, usize::MAX), serial).unwrap());
        let (_, t_full) = if only_follow { (Vec::new(), 0.0) } else { best(|| deflate(&t.plain, settings)) };
        println!(
            "{n} level {} plain {} same {} deflated {} exceptions {} tokens {} inflate {:.6} index {:.6} follow {:.6} full {:.6} fsteps {} steps {}",
            settings.level,
            t.plain.len(),
            out == s.raw,
            dec.deflated,
            enc.exceptions.len(),
            dec.tokens.len(),
            t_inflate,
            t_index,
            t_all,
            t_full,
            dec.steps,
            ndelta_deflate::zlib::chain_steps(&t.plain, settings)
        );
    }
}
