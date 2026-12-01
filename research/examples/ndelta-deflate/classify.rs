//! Research tool: `classify LIST` for each deflate stream of the files in LIST that no zlib
//! setting rebuilds: its block structure (empty blocks, where), and the zlib setting whose
//! tokens agree longest with its own (the first block's length fixing the memory level).
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stdout, clippy::cast_precision_loss)]

use std::collections::HashSet;

use ndelta_deflate::inflate::{Coding, inflate_tokens};
use ndelta_deflate::zlib::{Settings, Strategy, Tool, deflate, find_inflated};

#[path = "shared/streams.rs"]
mod streams;

fn main() {
    let list = std::fs::read_to_string(std::env::args().nth(1).unwrap()).unwrap();
    let mut seen = HashSet::new();
    for path in list.lines() {
        let Ok(data) = std::fs::read(path) else { continue };
        for s in streams::streams(&data) {
            if !seen.insert(s.raw.clone()) {
                continue;
            }
            let Ok(t) = inflate_tokens(&s.raw, streams::LIMIT) else { continue };
            if find_inflated(&t, &s.raw).is_some() || t.tokens.is_empty() {
                continue;
            }
            let empty: Vec<String> = t
                .blocks
                .iter()
                .enumerate()
                .filter(|(_, b)| b.plain.is_empty())
                .map(|(i, b)| {
                    let k = match b.coding {
                        Coding::Stored { .. } => "s",
                        Coding::Fixed => "f",
                        Coding::Dynamic(_) => "d",
                    };
                    format!("{i}{k}{}", if b.last { "L" } else { "" })
                })
                .collect();
            let first = t.blocks[0].tokens.len();
            let mems: Vec<u8> = (1..=9u8).filter(|&m| (1usize << (m + 6)) - 1 == first || t.blocks[0].last).collect();
            let mut best = (0usize, None);
            for &mem_level in &mems {
                for strategy in [Strategy::Default, Strategy::Filtered] {
                    for level in 1..=9u8 {
                        if strategy == Strategy::Filtered && level < 4 {
                            continue;
                        }
                        let set = Settings { level, mem_level, window_bits: 15, strategy, tool: Tool::Zlib };
                        let ours = inflate_tokens(&deflate(&t.plain, set), streams::LIMIT).unwrap();
                        let same = ours.tokens.iter().zip(&t.tokens).take_while(|(x, y)| x == y).count();
                        if same > best.0 {
                            best = (same, Some(set));
                        }
                    }
                }
            }
            println!(
                "{} {} raw {} blocks {} first {} empty [{}] best {:?} agree {:.1}%",
                s.kind,
                path,
                s.raw.len(),
                t.blocks.len(),
                first,
                empty.join(","),
                best.1.map(Settings::to_bytes),
                100.0 * best.0 as f64 / t.tokens.len() as f64
            );
        }
    }
}
