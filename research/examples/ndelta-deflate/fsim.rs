//! Research tool: `fsim BASE NEW`: for each deflate stream of NEW that differs from its base
//! counterpart (zip entries by name, other streams by order), a simulation from both streams'
//! tokens of following by validity: the base's tokens are taken, whatever the text, while each
//! is a literal or a copy whose source in the stream's own text holds its bytes, and is the
//! stream's token (else an exception, sent); after a base token that cannot be taken the
//! stream's own tokens are made (deflated) until, right after a copy and after AGREE own
//! tokens equal to the base's before it, a base token after a copy starts at the place the
//! last one taken leads to, or at a place found by the 16 bytes around it. For AGREE of 0, 1,
//! 2, 4, 8 and 16: the bytes deflated, the exceptions and their bytes (varint gaps), the times
//! the base's tokens are left.
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stdout, clippy::cast_precision_loss, clippy::many_single_char_names, clippy::cast_possible_wrap, clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::too_many_lines, clippy::needless_range_loop, clippy::format_push_string)]

use std::collections::HashMap;

use ndelta_deflate::inflate::{Coding, Stream, Token, inflate_tokens};

#[path = "shared/streams.rs"]
mod streams;
use streams::{LIMIT, streams};

/// A stored block among the tokens.
const STORED: u32 = u32::MAX;

/// Each token's (or stored block's) plain start, shape (0: a literal; a copy's length and
/// distance; [`STORED`]) and length.
fn tokens(s: &Stream) -> Vec<(u32, u32, u32)> {
    let mut out = Vec::with_capacity(s.tokens.len() + s.blocks.len());
    for b in &s.blocks {
        if matches!(b.coding, Coding::Stored { .. }) {
            if !b.plain.is_empty() {
                out.push((b.plain.start as u32, STORED, b.plain.len() as u32));
            }
            continue;
        }
        let mut p = b.plain.start as u32;
        for &t in &s.tokens[b.tokens.clone()] {
            let (shape, len) = match t {
                Token::Literal(_) => (0, 1),
                Token::Copy { len, dist } => (u32::from(len) << 16 | u32::from(dist), u32::from(len)),
            };
            out.push((p, shape, len));
            p += len;
        }
    }
    out
}

fn key(text: &[u8], at: usize) -> Option<u64> {
    let b = text.get(at.checked_sub(8)?..at + 8)?;
    Some(b.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &x| (h ^ u64::from(x)).wrapping_mul(0x100_0000_01b3)))
}

fn gap_bytes(g: u32) -> usize {
    if g < 128 { 1 } else if g < 16384 { 2 } else if g < (1 << 21) { 3 } else { 4 }
}

const AGREES: [usize; 6] = [0, 1, 2, 4, 8, 16];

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
    let mut total_plain = 0usize;
    // Per AGREE: deflated, exceptions, their bytes, leaves.
    let mut tot = [[0usize; 4]; AGREES.len()];
    for s in &ns {
        let idx = order.entry(s.kind).or_insert(0usize);
        let k = if s.kind == "zip" { by_name.get(&format!("zip:{}", s.name)).copied() } else { Some(*idx) };
        *idx += 1;
        let Some(b) = k.and_then(|k| bs.get(k)) else { continue };
        if b.raw == s.raw {
            continue;
        }
        let (Ok(sb), Ok(sn)) = (inflate_tokens(&b.raw, LIMIT), inflate_tokens(&s.raw, LIMIT)) else { continue };
        let (tb, tn) = (tokens(&sb), tokens(&sn));
        let (text, n) = (&sn.plain[..], sn.plain.len());
        let fresh_b = |j: usize| j == 0 || (tb[j - 1].1 != 0 && tb[j - 1].1 != STORED);
        // The base's tokens after a copy by the 16 bytes around their start (the last such).
        let mut table: HashMap<u64, u32> = HashMap::new();
        for j in 1..tb.len() {
            if fresh_b(j)
                && let Some(h) = key(&sb.plain, tb[j].0 as usize)
            {
                table.insert(h, j as u32);
            }
        }
        total_plain += n;
        let mut line = format!("{} {:?} plain {} tokens {}", s.kind, s.name, n, tn.len());
        for (ai, &agree) in AGREES.iter().enumerate() {
            let (mut deflated, mut xn, mut xb, mut leaves) = (0usize, 0usize, 0usize, 0usize);
            let mut last_x = 0u32;
            let mut i = 0usize;
            // Following from base token `j`, or making own tokens.
            let mut follow: Option<usize> = None;
            let mut shift: i64 = 0;
            let (mut no_join_before, mut own_from) = (0usize, 0usize);
            // After the last copy taken in this stretch.
            let mut after_copy = 0usize;
            while i < tn.len() {
                let p = tn[i].0 as usize;
                if let Some(j) = follow {
                    let valid = tb.get(j).is_some_and(|&(_, shape, len)| {
                        let (len, dist) = (len as usize, (shape & 0xffff) as usize);
                        shape == 0 || (shape != STORED && dist <= p && p + len <= n && text[p..p + len] == text[p - dist..p - dist + len])
                    });
                    if valid && tb[j].1 == tn[i].1 {
                        i += 1;
                        follow = Some(j + 1);
                        if tb[j].1 != 0 {
                            after_copy = i;
                        }
                        continue;
                    }
                    if valid {
                        xn += 1;
                        xb += gap_bytes(p as u32 - last_x);
                        last_x = p as u32;
                    }
                    // The literals after the last copy taken are the parse's to make again.
                    leaves += 1;
                    i = after_copy;
                    follow = None;
                    no_join_before = p + 1;
                    own_from = i;
                    continue;
                }
                let fresh = i == 0 || (tn[i - 1].1 != 0 && tn[i - 1].1 != STORED);
                if fresh && p >= no_join_before && i - own_from >= agree {
                    let agrees = |j: usize| j >= agree && fresh_b(j) && (0..agree).all(|k| tb[j - 1 - k].1 == tn[i - 1 - k].1);
                    let q = p as i64 + shift;
                    let mut found = (q >= 0).then(|| tb.binary_search_by_key(&(q as u32), |t| t.0).ok()).flatten().filter(|&j| agrees(j));
                    if found.is_none()
                        && let Some(&j) = key(text, p).and_then(|h| table.get(&h))
                    {
                        let (j, q) = (j as usize, tb[j as usize].0 as usize);
                        if sb.plain.get(q - 8..q + 8) == text.get(p - 8..p + 8) && agrees(j) {
                            found = Some(j);
                        }
                    }
                    if let Some(j) = found {
                        follow = Some(j);
                        shift = i64::from(tb[j].0) - p as i64;
                        after_copy = i;
                        continue;
                    }
                }
                deflated += tn[i].2 as usize;
                i += 1;
            }
            for (t, v) in tot[ai].iter_mut().zip([deflated, xn, xb, leaves]) {
                *t += v;
            }
            line += &format!(" | a{agree} defl {:.1}% x {xn} ({xb} B) leaves {leaves}", 100.0 * deflated as f64 / n.max(1) as f64);
        }
        if verbose {
            println!("{line}");
        }
    }
    let mut line = format!("TOTAL plain {total_plain}");
    for (ai, &agree) in AGREES.iter().enumerate() {
        line += &format!(" | a{agree} {} {} {} {}", tot[ai][0], tot[ai][1], tot[ai][2], tot[ai][3]);
    }
    println!("{line}");
}
