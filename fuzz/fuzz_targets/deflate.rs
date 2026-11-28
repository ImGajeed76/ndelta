#![no_main]

use libfuzzer_sys::fuzz_target;
use ndelta_deflate::inflate::{inflate, inflate_packed, inflate_tokens};
use ndelta_deflate::zlib::{Chunks, Following, Recipe, Settings, deflate, deflate_following, deflate_parallel, deflate_recipe, find, find_recipe, follow_tokens, reproduces, reproduces_recipe};

/// The pieces one after another.
fn one<'a>(n: usize, f: &(dyn Fn(usize) -> ndelta_deflate::zlib::Piece<'a> + Sync)) -> Vec<ndelta_deflate::zlib::Piece<'a>> {
    (0..n).map(f).collect()
}

// The first two bytes pick the settings: the stream inflates back, reproduces itself, and the
// settings found for it rebuild it. A third byte with bit 0 set deflates the text repeated
// to over 64 KiB in pieces (bit 1: with dictionaries); with bit 2 set instead, the repeated
// text deflated in parallel pieces is the same stream; with bits 1 and 2 (not 0), the repeated
// text with the text put in somewhere, deflated following the first one's stream, is too.
fuzz_target!(|data: &[u8]| {
    let Some((&[a, b, c], plain)) = data.split_first_chunk::<3>() else { return };
    let Some(settings) = Settings::from_bytes([a % 160, b]) else { return };
    if c & 7 == 6 && !plain.is_empty() {
        let base: Vec<u8> = plain.iter().copied().cycle().take(150_000).collect();
        let mut new = base.clone();
        let at = usize::from(c >> 3) * 4567 % new.len();
        new.splice(at..at, plain.iter().rev().copied());
        let (base_stream, want) = (deflate(&base, settings), deflate(&new, settings));
        let following = Following::new(&base, inflate_packed(&base_stream, base.len()).expect("inflates")).expect("its own tokens");
        let inflated = inflate_tokens(&want, new.len()).expect("inflates");
        if let Some(found) = follow_tokens(&new, settings, &following, Some(&inflated), &[], one) {
            // Written in one pass (`serial`, as `one` maps on one thread) or not: the same stream.
            for serial in [true, false] {
                let got = deflate_following(&new, settings, (&following, &found.exceptions), (1 + usize::from(c >> 6), serial, usize::MAX), one).expect("its own exceptions");
                assert!(got == want, "following, serial {serial}");
            }
        }
        return;
    }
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
