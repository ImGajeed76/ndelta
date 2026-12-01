//! Compares two frames block by block: the first block whose offsets or bytes differ, with
//! the decoded offset where it starts.
#![allow(clippy::print_stdout, clippy::unwrap_used)]
#[cfg(not(ndelta_research))]
fn main() {
    eprintln!("zblocks needs a research build: RUSTFLAGS=\"--cfg ndelta_knobs --cfg ndelta_research\"");
}

#[cfg(ndelta_research)]
fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let (x, y) = (std::fs::read(&a[0]).unwrap(), std::fs::read(&a[1]).unwrap());
    let (bx, by) = (ndelta_zstd::block_starts(&x), ndelta_zstd::block_starts(&y));
    println!("{} and {} blocks", bx.len(), by.len());
    for k in 0..bx.len().min(by.len()) {
        let end_x = bx.get(k + 1).map_or(x.len(), |b| b.0);
        let end_y = by.get(k + 1).map_or(y.len(), |b| b.0);
        if bx[k] != by[k] || x[bx[k].0..end_x] != y[by[k].0..end_y] {
            println!("block {k}: {:?} vs {:?}, sizes {} vs {}", bx[k], by[k], end_x - bx[k].0, end_y - by[k].0);
            if k > 0 {
                println!("previous: {:?}", bx[k - 1]);
            }
            let (sx, sy) = (ndelta_zstd::block_sequences(&x, k), ndelta_zstd::block_sequences(&y, k));
            let mut pos = bx[k].1;
            for (j, (a, b)) in sx.iter().zip(&sy).enumerate() {
                if a != b {
                    println!("sequence {j} at content {pos}: ours {a:?} vs theirs {b:?}");
                    for (q, (c, e)) in sx.iter().zip(&sy).enumerate().skip(j).take(6) {
                        println!("  {q}: {c:?} {e:?}");
                    }
                    return;
                }
                pos += (a.0 + a.1) as usize;
            }
            println!("{} vs {} sequences, equal where both", sx.len(), sy.len());
            return;
        }
    }
    println!("no difference in common blocks");
}
