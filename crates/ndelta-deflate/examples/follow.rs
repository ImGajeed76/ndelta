//! Research tool: `follow BASE NEW...`: for the first deflate stream of each NEW whose settings
//! zlib's deflate finds, whether following the first stream of BASE (`zlib::follow_tokens`)
//! gives its bytes, how much of it was deflated, and the time against a full rebuild (one
//! thread and in pieces on 8; not with `FOLLOW_QUICK` set).
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stdout, clippy::cast_precision_loss)]

#[path = "shared/streams.rs"]
mod streams;

use std::time::Instant;

use ndelta_deflate::inflate::{inflate_packed, inflate_tokens};
use ndelta_deflate::zlib::{Following, deflate, deflate_following, deflate_parallel, find_recipe};

fn par<'a>(n: usize, f: &(dyn Fn(usize) -> ndelta_deflate::zlib::Piece<'a> + Sync)) -> Vec<ndelta_deflate::zlib::Piece<'a>> {
    std::thread::scope(|sc| {
        let hs: Vec<_> = (0..n).map(|k| sc.spawn(move || f(k))).collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    })
}

fn best<T>(f: impl Fn() -> T) -> (T, f64) {
    let mut t = f64::MAX;
    let mut out = None;
    for _ in 0..3 {
        let s = Instant::now();
        out = Some(f());
        t = t.min(s.elapsed().as_secs_f64());
    }
    (out.unwrap(), t)
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let base_file = std::fs::read(&a[0]).unwrap();
    let base_raw = streams::streams(&base_file).into_iter().next().unwrap().raw;
    let base_inflated = inflate_tokens(&base_raw, streams::LIMIT).unwrap();
    let base_recipe = find_recipe(&base_inflated, &base_raw).map(|r| (r.settings.level, r.settings.tool));
    let base_plain = base_inflated.plain;
    for f in &a[1..] {
        let data = std::fs::read(f).unwrap();
        let s = streams::streams(&data).into_iter().next().unwrap();
        let t = inflate_tokens(&s.raw, streams::LIMIT).unwrap();
        let Some(recipe) = find_recipe(&t, &s.raw) else {
            println!("{f}: no recipe");
            continue;
        };
        let settings = recipe.settings;
        let (packed, t_inflate) = best(|| inflate_packed(&base_raw, streams::LIMIT).unwrap());
        let (base, t_index) = best(|| Following::new(&base_plain, packed.clone()).unwrap());
        let Some(enc) = ndelta_deflate::zlib::follow_tokens(&t.plain, settings, &base, Some(&t), &[], par) else {
            println!("{} {:?} base {:?}: parse differs", f.rsplit('/').next().unwrap(), (settings.level, settings.tool), base_recipe);
            continue;
        };
        let (dec, t_follow) = best(|| ndelta_deflate::zlib::follow_tokens(&t.plain, settings, &base, None, &enc.exceptions, par).unwrap());
        let (tokens, deflated, exceptions) = (dec.tokens, dec.deflated, enc.exceptions.len());
        let piece = t.plain.len().div_ceil(32).max(1 << 19);
        let (least, t_estimate) = best(|| t.plain.len() - base.followable(&t.plain, 0, t.plain.len()));
        let (out, t_all) = best(|| deflate_following(&t.plain, settings, (&base, &enc.exceptions), (usize::MAX, false, usize::MAX), par).unwrap());
        let quick = std::env::var_os("FOLLOW_QUICK").is_some();
        let (_, t_seq) = if quick { (Vec::new(), 0.0) } else { best(|| deflate(&t.plain, settings)) };
        let (_, t_par) = if quick { (Vec::new(), 0.0) } else { best(|| deflate_parallel(&t.plain, settings, piece, par)) };
        // The exceptions as varints of the gaps between them.
        let mut prev = 0u32;
        let exception_bytes: usize = enc.exceptions.iter().map(|&e| { let g = e - prev; prev = e; (32 - g.max(1).leading_zeros()).div_ceil(7) as usize }).sum();
        println!(
            "{} {:?} base {:?} plain {} same {} deflated {:.1}% (at least {:.1}%, estimated in {:.4} s) exceptions {} ({} B) tokens {} | inflate base {:.3} index {:.3} follow {:.3} +write {:.3} | full 1 thread {:.3}, 8 threads {:.3}",
            f.rsplit('/').next().unwrap(),
            (settings.level, settings.tool),
            base_recipe,
            t.plain.len(),
            out == s.raw,
            100.0 * deflated as f64 / t.plain.len() as f64,
            100.0 * least as f64 / t.plain.len() as f64,
            t_estimate,
            exceptions,
            exception_bytes,
            tokens.len(),
            t_inflate,
            t_index,
            t_follow,
            t_all,
            t_seq,
            t_par
        );
    }
}
