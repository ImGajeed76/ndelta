//! Research tool: `xdiv FILE LEVEL [c|r]`: where the first deflate stream in FILE (its first
//! MiB) first parts from zlib's deflate at LEVEL (memory level 8; `c` Chromium's, `r` its
//! earlier CRC-32C hash), the next 40 differing tokens of each side with the text there.
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stdout, clippy::many_single_char_names)]
use ndelta_deflate::inflate::{inflate_tokens, Token};
use ndelta_deflate::zlib::{Settings, Strategy, Tool, deflate};
#[path = "shared/streams.rs"]
mod streams;
fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let data = std::fs::read(&a[0]).unwrap();
    let level: u8 = a[1].parse().unwrap();
    let s = streams::streams(&data).into_iter().next().unwrap();
    let t = inflate_tokens(&s.raw, streams::LIMIT).unwrap();
    let plain = &t.plain[..t.plain.len().min(1 << 20)];
    let ours = inflate_tokens(&deflate(plain, Settings { level, mem_level: 8, window_bits: 15, strategy: Strategy::Default, tool: match a.get(2).map(String::as_str) { Some("c") => Tool::Chromium, Some("r") => Tool::ChromiumCrc, _ => Tool::Zlib } }), streams::LIMIT).unwrap();
    let mut shown = 0;
    let (mut i, mut j, mut pi, mut pj) = (0usize, 0usize, 0usize, 0usize);
    let len = |t: &Token| match *t { Token::Literal(_) => 1, Token::Copy { len, .. } => usize::from(len) };
    while i < t.tokens.len() && j < ours.tokens.len() && shown < 40 {
        if pi == pj && t.tokens[i] == ours.tokens[j] { pi += len(&t.tokens[i]); pj += len(&ours.tokens[j]); i += 1; j += 1; continue; }
        if pi <= pj { println!("at {pi} theirs {:?}  ctx {:?}", t.tokens[i], String::from_utf8_lossy(&t.plain[pi..(pi + 12).min(t.plain.len())])); pi += len(&t.tokens[i]); i += 1; }
        else { println!("at {pj}   ours {:?}", ours.tokens[j]); pj += len(&ours.tokens[j]); j += 1; }
        shown += 1;
    }
}
