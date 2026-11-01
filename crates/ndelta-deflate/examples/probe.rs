//! Research tool: `probe FILE` for the first deflate stream in FILE: per zlib setting with
//! its first block's length, how far its tokens and block ends agree with the stream's.
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stdout, clippy::many_single_char_names, clippy::cast_precision_loss)]

use ndelta_deflate::inflate::inflate_tokens;
use ndelta_deflate::zlib::{Settings, Strategy, Tool, deflate};

#[path = "shared/streams.rs"]
mod streams;

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let data = std::fs::read(&a[0]).unwrap();
    let s = streams::streams(&data).into_iter().next().unwrap();
    let t = inflate_tokens(&s.raw, streams::LIMIT).unwrap();
    let ends: Vec<usize> = t.blocks.iter().map(|b| b.tokens.end).collect();
    println!("{} tokens, {} blocks, first ends {:?}", t.tokens.len(), ends.len(), &ends[..ends.len().min(6)]);
    if let Some(spec) = a.get(1) {
        let v: Vec<u8> = spec.split(',').map(|x| x.parse().unwrap()).collect();
        let set = Settings { level: v[0], mem_level: v[1], window_bits: v[2], strategy: Strategy::ALL[usize::from(v[3])], tool: Tool::Zlib };
        let ours = inflate_tokens(&deflate(&t.plain, set), streams::LIMIT).unwrap();
        let show = |x: &ndelta_deflate::inflate::Stream| {
            x.blocks.iter().rev().take(3).map(|b| format!("[{:?} last={} tokens {:?} plain {:?}]", match &b.coding { ndelta_deflate::inflate::Coding::Dynamic(_) => "dyn".to_string(), c => format!("{c:?}") }, b.last, b.tokens, b.plain)).collect::<Vec<_>>().join(" ")
        };
        println!("theirs: {} blocks, tail bits {}: {}", t.blocks.len(), t.tail_bits, show(&t));
        println!("ours:   {} blocks: {}", ours.blocks.len(), show(&ours));
        return;
    }
    for mem_level in 1..=9u8 {
        if (1usize << (mem_level + 6)) - 1 != t.blocks[0].tokens.len() && !t.blocks[0].last {
            continue;
        }
        for strategy in [Strategy::Default, Strategy::Filtered] {
            for level in 1..=9u8 {
                let set = Settings { level, mem_level, window_bits: 15, strategy, tool: Tool::Zlib };
                let ours = inflate_tokens(&deflate(&t.plain, set), streams::LIMIT).unwrap();
                let same = ours.tokens.iter().zip(&t.tokens).take_while(|(x, y)| x == y).count();
                let our_ends: Vec<usize> = ours.blocks.iter().map(|b| b.tokens.end).collect();
                let same_ends = our_ends.iter().zip(&ends).take_while(|(x, y)| x == y).count();
                let same_blocks = ours.blocks.iter().zip(&t.blocks).take_while(|(x, y)| x.coding == y.coding && x.tokens == y.tokens).count();
                println!("{set:?}: tokens agree {same}/{} ({:.1}%), block ends {same_ends}/{}, blocks coded alike {same_blocks}", t.tokens.len(), 100.0 * same as f64 / t.tokens.len() as f64, ends.len());
            }
        }
    }
}
