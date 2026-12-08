#![no_main]

use libfuzzer_sys::fuzz_target;
use ndelta::Version;

mod oracle;

// The input is three versions and a fourth: encoded after the three (given whole), it must
// decode after them given whole and as deltas; the input as a delta after them must not panic.
fuzz_target!(|data: &[u8]| {
    let Some((&split, rest)) = data.split_first() else {
        return;
    };
    let quarter = rest.len() / 4;
    let first = usize::from(split) * quarter / 256;
    let v: [&[u8]; 4] = [&rest[..first], &rest[first..quarter * 2], &rest[quarter * 2..quarter * 3], &rest[quarter * 3..]];
    let whole: Vec<Version> = v[..3].iter().map(|d| Version::Data(d)).collect();
    let options = ndelta::Options::level(usize::from(split % 4) as u8);
    let delta = ndelta::encode_with(&whole, v[3], options).expect("versions given whole");
    assert_eq!(ndelta::decode(&whole, &delta).expect("own delta must decode"), v[3]);
    let d1 = ndelta::encode_with(&whole[..1], v[1], options).expect("whole");
    let d2 = ndelta::encode_with(&whole[..2], v[2], options).expect("whole");
    let mixed = [Version::Data(v[0]), Version::Delta(&d1), Version::Delta(&d2)];
    assert_eq!(ndelta::decode(&mixed, &delta).expect("own deltas must decode"), v[3]);
    // No memory limit, the output at most 16 MiB: memory linear in the versions and the delta, no
    // allocation past what a 32-bit `Vec` holds (C21).
    let sizes = (v[..3].iter().map(|v| v.len()).sum(), data.len(), 1 << 24);
    let free = ndelta::DecodeOptions::default().max_output(1 << 24).threads(2);
    let _ = oracle::unlimited("history", 2, sizes, || ndelta::decode_with(&whole, data, free));
    let _ = ndelta::decode_with(&[Version::Data(v[0]), Version::Delta(data)], &delta, ndelta::DecodeOptions::default().max_output(1 << 24));
});
