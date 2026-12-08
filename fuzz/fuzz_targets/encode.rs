#![no_main]

//! The encoder on crafted inputs, with the memory oracle: a base and a new version made by a
//! structured generator (DEX, TrueType font, gzip or zip) or split from the input as they are,
//! encoded at levels 0 to 3 on one thread or two. The delta must decode back, and the encode must
//! hold memory linear in the two inputs, with no single allocation past what a 32-bit `Vec`
//! holds (C21: the encoder had no memory oracle; DEX anchors took 96 GiB from 50 KB).

use libfuzzer_sys::fuzz_target;

mod oracle;
mod shapes;

fuzz_target!(|data: &[u8]| {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    let (base, new) = match mode % 4 {
        0 => {
            let at = rest.len() / 2;
            (rest[..at].to_vec(), rest[at..].to_vec())
        }
        kind => {
            // Two inputs of one kind: the first half of the bytes makes the base, the second
            // (often the same structures, changed) the new version.
            let at = rest.len() / 2;
            let make = |bytes: &[u8]| {
                let mut b = shapes::Bytes(bytes);
                match kind {
                    1 => shapes::dex(&mut b),
                    2 => shapes::font(&mut b),
                    _ => shapes::archive(&mut b),
                }
            };
            (make(&rest[..at]), make(&rest[at..]))
        }
    };
    let level = (mode >> 2) % 4;
    let threads = 1 + usize::from(mode >> 4 & 1);
    let options = ndelta::Options::level(level).threads(threads);
    let delta = oracle::encoding("encode", threads, (base.len(), new.len()), || {
        ndelta::encode_with(&base[..], &new, options)
    });
    assert!(
        ndelta::decode(&base[..], &delta).expect("own delta must decode") == new,
        "level {level}, {threads} threads"
    );
});
