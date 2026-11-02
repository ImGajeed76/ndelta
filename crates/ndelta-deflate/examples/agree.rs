//! Research tool: `agree FILE [N]` for the N-th deflate stream in FILE: how many of its tokens
//! (ignoring blocks) equal those zlib's levels write, at memory levels 8 and 9, and Chromium's
//! (both hashes) at memory level 8.
#![allow(clippy::unwrap_used, clippy::many_single_char_names, missing_docs, clippy::print_stdout, clippy::cast_precision_loss)]

use ndelta_deflate::inflate::inflate_tokens;
use ndelta_deflate::zlib::{Settings, Strategy, Tool, deflate};

#[path = "shared/streams.rs"]
mod streams;

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let data = std::fs::read(&a[0]).unwrap();
    let n: usize = a.get(1).map_or(0, |x| x.parse().unwrap());
    let s = streams::streams(&data).into_iter().nth(n).unwrap();
    let t = inflate_tokens(&s.raw, streams::LIMIT).unwrap();
    let limit = t.plain.len().min(4 << 20);
    let plain = &t.plain[..limit];
    let ntok = t.tokens.iter().scan(0usize, |p, tok| { let at = *p; *p += match *tok { ndelta_deflate::inflate::Token::Literal(_) => 1, ndelta_deflate::inflate::Token::Copy { len, .. } => usize::from(len) }; Some(at) }).take_while(|&at| at < limit.saturating_sub(300)).count();
    println!("{} tokens in the first {} bytes, {} blocks, first {}", ntok, limit, t.blocks.len(), t.blocks[0].tokens.len());
    for strategy in [Strategy::Default, Strategy::Filtered] {
        for (mem_level, tool) in [(8u8, Tool::Zlib), (9, Tool::Zlib), (8, Tool::Chromium), (8, Tool::ChromiumCrc)] {
            for level in 1..=9u8 {
                let ours = inflate_tokens(&deflate(plain, Settings { level, mem_level, window_bits: 15, strategy, tool }), streams::LIMIT).unwrap();
                let first = ours.tokens.iter().zip(&t.tokens).take_while(|(x, y)| x == y).count();
                // Tokens equal at the same plain offset, after any divergence.
                let pos = |v: &[ndelta_deflate::inflate::Token]| { let mut p = 0usize; v.iter().map(|tok| { let at = p; p += match *tok { ndelta_deflate::inflate::Token::Literal(_) => 1, ndelta_deflate::inflate::Token::Copy { len, .. } => usize::from(len) }; (at, *tok) }).collect::<std::collections::HashMap<_, _>>() };
                let theirs = pos(&t.tokens[..ntok]);
                let mine = pos(&ours.tokens);
                let same = theirs.iter().filter(|(at, tok)| mine.get(at) == Some(tok)).count();
                println!("L{level} mem {mem_level} {tool:?} {strategy:?}: first divergence at token {first}, same at offset {:.2}%", 100.0 * same as f64 / ntok as f64);
            }
        }
    }
}
