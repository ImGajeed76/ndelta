#![no_main]

use libfuzzer_sys::fuzz_target;

// The input is split into a base and a new version; every level must roundtrip, and so must
// the streaming API at the level the split byte picks (decoded with the base as it is and
// with the base the decoder may filter in place, which it must give back unchanged).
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
    let level = split % (ndelta::Options::MAX_LEVEL + 1);
    let mut delta = Vec::new();
    ndelta::encode_stream(base, new, new.len() as u64, &mut delta, ndelta::Options::level(level)).expect("encodes in memory");
    let mut back = Vec::new();
    ndelta::decode_stream(base, &delta[..], &mut back).expect("own stream delta must decode");
    assert_eq!(back, new, "stream, level {level}");
    let mut filtered = base.to_vec();
    back.clear();
    ndelta::decode_stream_mut(&mut filtered, &delta[..], &mut back).expect("own stream delta must decode in place");
    assert_eq!(back, new, "stream in place, level {level}");
    assert_eq!(filtered, base, "base given back, level {level}");
});
