//! Research tool: `resync BASE NEW` for each deflate stream of NEW that differs from its base
//! counterpart (zip entries by name, other streams by order), how much of NEW's tokens equal
//! the base's at the same place in the content: the leading and trailing tokens that agree,
//! and all tokens that agree at an aligned position (alignment by 32-byte anchors). A decoder
//! holding the base stream would only re-deflate the rest.
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stdout, clippy::cast_precision_loss, clippy::many_single_char_names, clippy::cast_possible_wrap)]

use std::collections::HashMap;

use ndelta_deflate::inflate::{Stream, Token, inflate_tokens};
use ndelta_deflate::zlib::find_inflated;

#[path = "shared/streams.rs"]
mod streams;
use streams::{LIMIT, streams};

/// The plain offset at which each token starts.
fn starts(s: &Stream) -> Vec<usize> {
    let mut at = Vec::with_capacity(s.tokens.len());
    for b in &s.blocks {
        let mut p = b.plain.start;
        for t in &s.tokens[b.tokens.clone()] {
            at.push(p);
            p += match *t {
                Token::Literal(_) => 1,
                Token::Copy { len, .. } => usize::from(len),
            };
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

fn h32(d: &[u8]) -> u64 {
    d.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3))
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let base = std::fs::read(&a[0]).unwrap();
    let new = std::fs::read(&a[1]).unwrap();
    let bs = streams(&base);
    let ns = streams(&new);
    let mut by_name: HashMap<String, usize> = HashMap::new();
    for (k, s) in bs.iter().enumerate() {
        by_name.entry(format!("{}:{}", s.kind, s.name)).or_insert(k);
    }
    let mut order = HashMap::new();
    let (mut total, mut fixed_pre, mut fixed_suf, mut aligned) = (0usize, 0usize, 0usize, 0usize);
    for s in &ns {
        let idx = order.entry(s.kind).or_insert(0usize);
        let k = if s.kind == "zip" { by_name.get(&format!("zip:{}", s.name)).copied() } else { Some(*idx) };
        *idx += 1;
        let Some(b) = k.and_then(|k| bs.get(k)) else { continue };
        if b.raw == s.raw {
            continue;
        }
        let (Ok(tb), Ok(tn)) = (inflate_tokens(&b.raw, LIMIT), inflate_tokens(&s.raw, LIMIT)) else { continue };
        let (sb, sn) = (find_inflated(&tb, &b.raw), find_inflated(&tn, &s.raw));
        let n = tn.plain.len();
        let (pb, pn) = (starts(&tb), starts(&tn));
        // Leading tokens that agree.
        let lead = tb.tokens.iter().zip(&tn.tokens).take_while(|(x, y)| x == y).count();
        let lead_bytes: usize = tn.tokens[..lead].iter().map(|&t| len_of(t)).sum();
        // Trailing tokens that agree, at the same distance from the end.
        let delta = n as isize - tb.plain.len() as isize;
        let mut trail = 0;
        while trail < tb.tokens.len().min(tn.tokens.len()) - lead {
            let (i, j) = (tn.tokens.len() - 1 - trail, tb.tokens.len() - 1 - trail);
            if tn.tokens[i] != tb.tokens[j] || pn[i] as isize - pb[j] as isize != delta {
                break;
            }
            trail += 1;
        }
        let trail_bytes: usize = tn.tokens[tn.tokens.len() - trail..].iter().map(|&t| len_of(t)).sum();
        // Any token that agrees with a base token at an aligned place.
        let mut anchors: HashMap<u64, usize> = HashMap::new();
        for q in (0..tb.plain.len().saturating_sub(32)).step_by(32) {
            anchors.entry(h32(&tb.plain[q..q + 32])).or_insert(q);
        }
        let base_at: HashMap<usize, usize> = pb.iter().enumerate().map(|(i, &p)| (p, i)).collect();
        let mut shift: isize = 0;
        let mut good: isize = 0;
        let mut same = 0usize;
        let mut p = 0;
        for (i, &t) in tn.tokens.iter().enumerate() {
            let at = pn[i];
            while p + 32 <= at + 1 && p + 32 <= n {
                if let Some(&q) = anchors.get(&h32(&tn.plain[p..p + 32])) {
                    shift = q as isize - p as isize;
                }
                p += 1;
            }
            let fits = |sh: isize| {
                let q = at as isize + sh;
                q >= 0 && base_at.get(&q.unsigned_abs()).is_some_and(|&j| tb.tokens[j] == t)
            };
            if let Some(sh) = [good, shift, 0, delta].into_iter().find(|&sh| fits(sh)) {
                good = sh;
                same += len_of(t);
            }
        }
        total += n;
        fixed_pre += lead_bytes;
        fixed_suf += trail_bytes;
        aligned += same;
        println!(
            "{} {:?} plain {} -> {}  zlib {:?}/{:?}  lead {:.1}% trail {:.1}% aligned {:.1}%",
            s.kind,
            s.name,
            tb.plain.len(),
            n,
            sb.map(ndelta_deflate::zlib::Settings::to_bytes),
            sn.map(ndelta_deflate::zlib::Settings::to_bytes),
            100.0 * lead_bytes as f64 / n as f64,
            100.0 * trail_bytes as f64 / n as f64,
            100.0 * same as f64 / n as f64
        );
    }
    if total > 0 {
        println!(
            "TOTAL changed streams plain {total}: lead+trail {:.1}%, aligned {:.1}%",
            100.0 * (fixed_pre + fixed_suf) as f64 / total as f64,
            100.0 * aligned as f64 / total as f64
        );
    }
}
