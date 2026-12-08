#![no_main]

use libfuzzer_sys::fuzz_target;
use std::sync::OnceLock;

mod oracle;

/// The one level to fuzz, if `FUZZ_LEVEL` names one (every level is slow: a run per level
/// executes far more inputs).
fn only_level() -> Option<u8> {
    static LEVEL: OnceLock<Option<u8>> = OnceLock::new();
    *LEVEL.get_or_init(|| std::env::var("FUZZ_LEVEL").ok()?.parse().ok().filter(|&l| l <= ndelta::Options::MAX_LEVEL))
}

// The input is split into a base and a new version; every level (or `FUZZ_LEVEL`) must
// roundtrip, and so must the streaming API at the level the split byte picks (or that one),
// decoded with the base as it is and with the base the decoder may filter in place, which it
// must give back unchanged.
fuzz_target!(|data: &[u8]| {
    let Some((&split, rest)) = data.split_first() else {
        return;
    };
    let at = usize::from(split) * rest.len() / 256;
    let (base, new) = rest.split_at(at);
    let levels = only_level().map_or(0..=ndelta::Options::MAX_LEVEL, |l| l..=l);
    let threads = std::thread::available_parallelism().map_or(1, usize::from);
    for level in levels {
        // Memory linear in the two versions, no allocation past what a 32-bit `Vec` holds (C21).
        let delta = oracle::encoding("roundtrip", threads, (base.len(), new.len()), || ndelta::encode_with(base, new, ndelta::Options::level(level)));
        let back = ndelta::decode(base, &delta).expect("own delta must decode");
        assert_eq!(back, new, "level {level}");
    }
    let level = only_level().unwrap_or(split % (ndelta::Options::MAX_LEVEL + 1));
    let mut delta = Vec::new();
    ndelta::encode_stream(base, new, new.len() as u64, &mut delta, ndelta::Options::level(level)).expect("encodes in memory");
    let mut back = Vec::new();
    ndelta::decode_stream(base, &delta[..], &mut back, ndelta::DecodeOptions::default()).expect("own stream delta must decode");
    assert_eq!(back, new, "stream, level {level}");
    let mut filtered = base.to_vec();
    back.clear();
    ndelta::decode_stream_mut(&mut filtered, &delta[..], &mut back, ndelta::DecodeOptions::default()).expect("own stream delta must decode in place");
    assert_eq!(back, new, "stream in place, level {level}");
    assert_eq!(filtered, base, "base given back, level {level}");
});
