//! Research tool: `tscript BASE NEW`: for each deflate stream of NEW that differs from its base
//! counterpart (zip entries by name, other streams by order), how much of its token structure
//! (literal or copy of a length and distance, whatever the literal's byte) is the base
//! stream's: runs of tokens taken from the base's (at the place the plain texts align, by
//! 32-byte anchors, or where the last run went on) and tokens sent as they are; the size of
//! such a script (raw, and deflated by zlib's level 9 as a stand-in for the delta's coder);
//! and the times (best of 3, one thread) of inflating the base's packed tokens, making the
//! stream's tokens from the script, and writing its blocks (`zlib::write_tokens`).
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stdout, clippy::cast_precision_loss, clippy::many_single_char_names, clippy::cast_possible_wrap, clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::too_many_lines)]

use std::collections::HashMap;
use std::time::Instant;

use ndelta_deflate::inflate::{Stream, Token, inflate_packed, inflate_tokens};
use ndelta_deflate::zlib::{Settings, deflate, find_recipe, write_tokens};

#[path = "shared/streams.rs"]
mod streams;
use streams::{LIMIT, streams};

fn serial<'a>(n: usize, f: &(dyn Fn(usize) -> ndelta_deflate::zlib::Piece<'a> + Sync)) -> Vec<ndelta_deflate::zlib::Piece<'a>> {
    (0..n).map(f).collect()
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

/// The plain offset at which each token starts.
fn starts(s: &Stream) -> Vec<u32> {
    let mut at = Vec::with_capacity(s.tokens.len());
    for b in &s.blocks {
        let mut p = b.plain.start;
        for t in &s.tokens[b.tokens.clone()] {
            at.push(p as u32);
            p += len_of(*t);
        }
    }
    at
}

fn len_of(t: Token) -> usize {
    match t {
        Token::Literal(_) => 1,
        Token::Copy { len, .. } => usize::from(len),
    }
}

/// A token's structure: 0 for a literal, else its length and distance.
fn shape(t: Token) -> u32 {
    match t {
        Token::Literal(_) => 0,
        Token::Copy { len, dist } => u32::from(len) << 16 | u32::from(dist),
    }
}

fn h32(d: &[u8]) -> u64 {
    d.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3))
}

fn varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn zigzag(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

/// The script's operations: a run of the base's tokens from an index, or tokens as they are.
enum Op {
    Run(u32, u32),
    Own(Vec<Token>),
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let min_run: usize = std::env::var("MINRUN").ok().and_then(|v| v.parse().ok()).unwrap_or(2);
    let base = std::fs::read(&a[0]).unwrap();
    let new = std::fs::read(&a[1]).unwrap();
    let bs = streams(&base);
    let ns = streams(&new);
    let mut by_name: HashMap<String, usize> = HashMap::new();
    for (k, s) in bs.iter().enumerate() {
        by_name.entry(format!("{}:{}", s.kind, s.name)).or_insert(k);
    }
    let mut order = HashMap::new();
    let mut tot = [0usize; 9];
    for s in &ns {
        let idx = order.entry(s.kind).or_insert(0usize);
        let k = if s.kind == "zip" { by_name.get(&format!("zip:{}", s.name)).copied() } else { Some(*idx) };
        *idx += 1;
        let Some(b) = k.and_then(|k| bs.get(k)) else { continue };
        if b.raw == s.raw {
            continue;
        }
        let (Ok(tb), Ok(tn)) = (inflate_tokens(&b.raw, LIMIT), inflate_tokens(&s.raw, LIMIT)) else { continue };
        if tb.blocks.iter().chain(&tn.blocks).any(|b| b.tokens.is_empty() && !b.plain.is_empty()) {
            println!("{} {:?} stored blocks: skipped", s.kind, s.name);
            continue;
        }
        let n = tn.plain.len();
        let (pb, pn) = (starts(&tb), starts(&tn));
        let (sb, sn): (Vec<u32>, Vec<u32>) = (tb.tokens.iter().map(|&t| shape(t)).collect(), tn.tokens.iter().map(|&t| shape(t)).collect());
        let mut anchors: HashMap<u64, u32> = HashMap::new();
        for q in (0..tb.plain.len().saturating_sub(32)).step_by(32) {
            anchors.entry(h32(&tb.plain[q..q + 32])).or_insert(q as u32);
        }
        let delta = n as i64 - tb.plain.len() as i64;
        let (mut shift, mut good): (i64, i64) = (0, 0);
        let mut p = 0usize;
        let mut ops: Vec<Op> = Vec::new();
        // Where the base's parse would go on after the last run and the tokens sent since.
        let mut expected = 0usize;
        let (mut i, mut taken, mut taken_bytes, mut own_lit, mut own_copy, mut lit_diff) = (0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
        let run_at = |i: usize, j: usize| sn[i..].iter().zip(&sb[j..]).take_while(|(x, y)| x == y).count();
        while i < sn.len() {
            let at = pn[i] as usize;
            while p + 32 <= at + 1 && p + 32 <= n {
                if let Some(&q) = anchors.get(&h32(&tn.plain[p..p + 32])) {
                    shift = i64::from(q) - p as i64;
                }
                p += 1;
            }
            let mut found = (0usize, 0usize, 0i64);
            if expected < sb.len() {
                found = (run_at(i, expected), expected, i64::from(pb[expected]) - at as i64);
            }
            for sh in [good, shift, 0, delta] {
                let q = at as i64 + sh;
                if q < 0 {
                    continue;
                }
                if let Ok(j) = pb.binary_search(&(q as u32)) {
                    let r = run_at(i, j);
                    if r > found.0 {
                        found = (r, j, sh);
                    }
                }
            }
            if found.0 >= min_run {
                lit_diff += tn.tokens[i..i + found.0].iter().zip(&tb.tokens[found.1..]).filter(|(x, y)| matches!(x, Token::Literal(_)) && x != y).count();
                ops.push(Op::Run(found.1 as u32, found.0 as u32));
                good = found.2;
                taken += found.0;
                taken_bytes += tn.tokens[i..i + found.0].iter().map(|&t| len_of(t)).sum::<usize>();
                i += found.0;
                expected = found.1 + found.0;
            } else {
                match tn.tokens[i] {
                    Token::Literal(_) => own_lit += 1,
                    Token::Copy { .. } => own_copy += 1,
                }
                if let Some(Op::Own(v)) = ops.last_mut() {
                    v.push(tn.tokens[i]);
                } else {
                    ops.push(Op::Own(vec![tn.tokens[i]]));
                }
                i += 1;
                expected += 1;
            }
        }
        // The script: runs as (count * 2, index against the expected one), own tokens as
        // (count * 2 + 1, then each: 0 for a literal, else length - 2 and the distance).
        let mut script = Vec::new();
        let mut exp = 0i64;
        let mut runs = 0usize;
        for op in &ops {
            match op {
                Op::Run(j, count) => {
                    runs += 1;
                    varint(&mut script, u64::from(*count) << 1);
                    varint(&mut script, zigzag(i64::from(*j) - exp));
                    exp = i64::from(*j) + i64::from(*count);
                }
                Op::Own(v) => {
                    varint(&mut script, (v.len() as u64) << 1 | 1);
                    for &t in v {
                        match t {
                            Token::Literal(_) => script.push(0),
                            Token::Copy { len, dist } => {
                                varint(&mut script, u64::from(len) - 2);
                                varint(&mut script, u64::from(dist));
                            }
                        }
                    }
                    exp += v.len() as i64;
                }
            }
        }
        let packed = deflate(&script, Settings::default()).len();
        // Times: the base's tokens, the stream's from the script, its blocks.
        let (base_packed, t_inflate) = best(|| inflate_packed(&b.raw, LIMIT).unwrap());
        drop(base_packed);
        let (made, t_make) = best(|| {
            let mut out: Vec<Token> = Vec::with_capacity(tn.tokens.len());
            let mut at = 0usize;
            for op in &ops {
                match op {
                    Op::Run(j, count) => {
                        for &t in &tb.tokens[*j as usize..(*j + *count) as usize] {
                            let t = if let Token::Literal(_) = t { Token::Literal(tn.plain[at]) } else { t };
                            at += len_of(t);
                            out.push(t);
                        }
                    }
                    Op::Own(v) => {
                        for &t in v {
                            at += len_of(t);
                            out.push(t);
                        }
                    }
                }
            }
            out
        });
        assert!(made == tn.tokens, "the script makes the stream's tokens");
        let recipe = if std::env::var_os("NORECIPE").is_some() { None } else { find_recipe(&tn, &s.raw) };
        let (same, t_write) = match recipe {
            Some(r) if r.chunks.is_none() && r.settings.level >= 4 => {
                let (out, t) = best(|| write_tokens(&tn.plain, r.settings, &made, true, serial));
                (i32::from(out == s.raw), t)
            }
            _ => (-1, 0.0),
        };
        for (t, v) in tot.iter_mut().zip([n, s.raw.len(), sn.len(), taken, own_lit + own_copy, script.len(), packed, runs, lit_diff]) {
            *t += v;
        }
        println!(
            "{} {:?} plain {} -> {} packed {} tokens {} taken {:.2}% ({:.2}% of bytes) runs {} own {}+{} litdiff {} script {} deflated {} level {} written {} inflate {:.6} make {:.6} write {:.6}",
            s.kind,
            s.name,
            tb.plain.len(),
            n,
            s.raw.len(),
            sn.len(),
            100.0 * taken as f64 / sn.len().max(1) as f64,
            100.0 * taken_bytes as f64 / n.max(1) as f64,
            runs,
            own_lit,
            own_copy,
            lit_diff,
            script.len(),
            packed,
            recipe.map_or(-1, |r| i32::from(r.settings.level)),
            same,
            t_inflate,
            t_make,
            t_write
        );
    }
    println!(
        "TOTAL plain {} packed {} tokens {} taken {:.2}% own {} script {} deflated {} runs {} litdiff {}",
        tot[0],
        tot[1],
        tot[2],
        100.0 * tot[3] as f64 / tot[2].max(1) as f64,
        tot[4],
        tot[5],
        tot[6],
        tot[7],
        tot[8]
    );
}
