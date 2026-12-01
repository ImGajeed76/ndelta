//! Contracts of the public types: `Encoder`, `Decoder` and `Chain` are `Send` and `Sync` (as
//! documented), print in a few bytes whatever they hold, and options that do the same compare
//! equal and make the same deltas.

#![allow(clippy::unwrap_used)]

use ndelta::{Chain, DecodeOptions, Decoder, Encoder, Options};

#[test]
fn handles_are_send_and_sync() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<Encoder>();
    send_sync::<Decoder>();
    send_sync::<Chain>();
}

fn text(len: usize) -> Vec<u8> {
    (0..).flat_map(|k: u32| format!("record {k:06}: value {}\n", k % 97).into_bytes()).take(len).collect()
}

#[test]
fn handles_print_without_their_contents() {
    let base = text(400_000);
    let mut new = base.clone();
    new.splice(1000..1000, b"inserted".iter().copied());
    let mut encoder = Encoder::new();
    let mut delta = Vec::new();
    encoder.encode_into(&base[..], &new, Options::level(5), &mut delta).unwrap();
    let mut decoder = Decoder::new();
    let mut out = Vec::new();
    decoder.decode_into(&base[..], &delta, DecodeOptions::new(), &mut out).unwrap();
    assert!(out == new, "decoded");
    let mut chain = Chain::new(Options::level(1));
    let _ = chain.push(&base);
    let _ = chain.push(&new);
    for shown in [format!("{encoder:?}"), format!("{decoder:?}"), format!("{chain:?}")] {
        assert!(shown.len() < 4096, "{} bytes: {}", shown.len(), &shown[..200]);
    }
    let shown = format!("{chain:?}");
    assert!(shown.starts_with("Chain") && shown.contains("versions: 2"), "{shown}");
}

#[test]
fn options_that_do_the_same_compare_equal() {
    for level in 0..=6 {
        let options = Options::level(level);
        assert_eq!(options, options.search_depth(1), "level {level}");
        assert_eq!(options, options.search_depth(0), "level {level}");
        assert_eq!(options.search_depth(4).search_depth(1), options, "level {level}");
        assert_ne!(options, options.search_depth(2), "level {level}");
        assert_ne!(options, options.max_slowdown(None), "level {level}");
    }
    // The levels' default caps (`Options::max_slowdown`): 125 at levels 0-3, 150 at 4, 400 at 5,
    // 1000 at 6.
    for (level, cap) in [(0, 125), (1, 125), (2, 125), (3, 125), (4, 150), (5, 400), (6, 1000)] {
        let options = Options::level(level);
        assert_eq!(options, options.max_slowdown(Some(cap)), "level {level}");
        assert_eq!(options.max_slowdown(Some(200)).max_slowdown(Some(cap)), options, "level {level}");
        assert_ne!(options, options.max_slowdown(Some(cap + 1)), "level {level}");
    }
    assert_eq!(Options::level(3).max_slowdown(Some(50)), Options::level(3).max_slowdown(Some(100)));
}

#[test]
fn equal_options_make_the_same_deltas() {
    let base = text(300_000);
    let mut new = base.clone();
    for k in 0..20 {
        let at = 5000 + k * 14_000;
        new.splice(at..at, format!("change {k}").into_bytes());
    }
    for (level, cap) in [(1, 125), (3, 125), (4, 150), (5, 400), (6, 1000)] {
        let options = Options::level(level).threads(1);
        let plain = ndelta::encode_with(&base[..], &new, options);
        assert!(ndelta::encode_with(&base[..], &new, options.search_depth(1)) == plain, "level {level}");
        assert!(ndelta::encode_with(&base[..], &new, options.max_slowdown(Some(cap))) == plain, "level {level}");
    }
}
