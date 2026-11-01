#![no_main]

use libfuzzer_sys::fuzz_target;
use ndelta_deflate::inflate::{inflate, inflate_tokens};
use ndelta_deflate::zlib::{Chunks, Recipe, Settings, deflate, deflate_parallel, deflate_recipe, find, find_recipe, reproduces, reproduces_recipe};

// The first two bytes pick the settings: the stream inflates back, reproduces itself, and the
// settings found for it rebuild it. A third byte with bit 0 set deflates the text repeated
// to over 64 KiB in pieces (bit 1: with dictionaries); with bit 2 set instead, the repeated
// text deflated in parallel pieces is the same stream.
fuzz_target!(|data: &[u8]| {
    let Some((&[a, b, c], plain)) = data.split_first_chunk::<3>() else { return };
    let Some(settings) = Settings::from_bytes([a % 160, b]) else { return };
    if c & 5 == 4 && !plain.is_empty() {
        let long: Vec<u8> = plain.iter().copied().cycle().take(150_000).collect();
        let pieces = deflate_parallel(&long, settings, (1 << 15) + usize::from(c >> 3) * 1013, |n, f| (0..n).map(f).collect());
        assert!(pieces == deflate(&long, settings), "in pieces");
        return;
    }
    if c & 1 == 0 {
        let stream = deflate(plain, settings);
        assert_eq!(inflate(&stream, plain.len()).map(|x| x.plain).as_deref(), Ok(plain));
        assert!(reproduces(plain, settings, &stream));
        let found = find(plain, &stream).expect("its own settings at least");
        assert_eq!(deflate(plain, found), stream);
        return;
    }
    if plain.is_empty() {
        return;
    }
    let long: Vec<u8> = plain.iter().copied().cycle().take(150_000).collect();
    let recipe = Recipe {
        settings,
        chunks: Some(Chunks { size: (1 << 16) + usize::from(c >> 2) * 997, dictionary: c & 2 != 0 }),
    };
    let stream = deflate_recipe(&long, recipe);
    let inflated = inflate_tokens(&stream, long.len()).expect("inflates");
    assert_eq!(inflated.plain, long);
    assert!(reproduces_recipe(&long, recipe, &stream));
    if let Some(found) = find_recipe(&inflated, &stream) {
        assert_eq!(deflate_recipe(&long, found), stream);
    }
});
