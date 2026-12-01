//! Research tool: `cstats FILE [N]`: what the corrections of the N-th deflate stream of FILE
//! are made of, and their size.
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stdout)]

#[cfg(ndelta_research)]
#[path = "shared/streams.rs"]
mod streams;

#[cfg(not(ndelta_research))]
fn main() {
    eprintln!("cstats needs a research build: RUSTFLAGS=\"--cfg ndelta_knobs --cfg ndelta_research\"");
}

#[cfg(ndelta_research)]
fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let data = std::fs::read(&a[0]).unwrap();
    let raw = if a[0].ends_with(".deflate") { data } else { streams::streams(&data).into_iter().nth(a.get(1).map_or(0, |x| x.parse().unwrap())).unwrap().raw };
    let t = ndelta_deflate::inflate::inflate_tokens(&raw, streams::LIMIT).unwrap();
    let st = ndelta_deflate::correct::stats(&t);
    let c = ndelta_deflate::correct::corrections_inflated(&t, &raw).map(|c| c.len());
    println!("raw {} plain {} corrections {c:?}\n{st:#?}", raw.len(), t.plain.len());
}
