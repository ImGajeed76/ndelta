#![no_main]

use libfuzzer_sys::fuzz_target;

// The input is split into a base and a new version; every level must roundtrip.
fuzz_target!(|data: &[u8]| {
    let Some((&split, rest)) = data.split_first() else {
        return;
    };
    let at = usize::from(split) * rest.len() / 256;
    let (base, new) = rest.split_at(at);
    for level in 0..=ndelta::Options::MAX_LEVEL {
        let delta = ndelta::encode_with(base, new, ndelta::Options::level(level));
        let back = ndelta::decode(base, &delta).expect("own delta must decode");
        assert_eq!(back, new, "level {level}");
    }
});
