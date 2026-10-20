//! Research tool: `blocks FILE [NAME]` lists the blocks of the first deflate stream in FILE
//! (or the zip entry NAME): coding, last flag, tokens, plain text range.
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stdout)]

use ndelta_deflate::inflate::{Coding, inflate_tokens};

#[path = "shared/streams.rs"]
mod streams;

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let data = std::fs::read(&a[0]).unwrap();
    let s = streams::streams(&data).into_iter().find(|s| a.get(1).is_none_or(|n| &s.name == n)).unwrap();
    let t = inflate_tokens(&s.raw, streams::LIMIT).unwrap();
    for b in &t.blocks {
        let k = match &b.coding {
            Coding::Stored { padding, len } => format!("stored({len}, pad {padding})"),
            Coding::Fixed => "fixed".to_owned(),
            Coding::Dynamic(h) => format!("dynamic(cl {})", h.cl_codes),
        };
        println!("{k} last={} tokens {} plain {}..{} ({})", b.last, b.tokens.len(), b.plain.start, b.plain.end, b.plain.len());
    }
}
