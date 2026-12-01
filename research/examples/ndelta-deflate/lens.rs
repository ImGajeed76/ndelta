//! Research tool: `lens FILE [N]`: the match lengths and distances of the N-th stream of FILE.
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stdout)]
use ndelta_deflate::inflate::Token;
#[path = "shared/streams.rs"]
mod streams;
fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let data = std::fs::read(&a[0]).unwrap();
    let raw = if a[0].ends_with(".deflate") { data } else { streams::streams(&data).into_iter().nth(a.get(1).map_or(0, |x| x.parse().unwrap())).unwrap().raw };
    let t = ndelta_deflate::inflate::inflate_tokens(&raw, streams::LIMIT).unwrap();
    let mut by_len = std::collections::BTreeMap::new();
    let (mut lits, mut far3, mut maxd) = (0, 0, 0);
    for tok in &t.tokens {
        match *tok {
            Token::Literal(_) => lits += 1,
            Token::Copy { len, dist } => {
                *by_len.entry(len.min(20)).or_insert(0) += 1;
                if len == 3 && dist > 4096 { far3 += 1; }
                maxd = maxd.max(dist);
            }
        }
    }
    println!("literals {lits}, len-3 matches beyond 4096 {far3}, max distance {maxd}, by length {by_len:?}");
}
