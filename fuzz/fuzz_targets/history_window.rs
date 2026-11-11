#![no_main]

use libfuzzer_sys::fuzz_target;
use ndelta::Version;

// Histories longer than the encoder looks back (`ndelta::history_window`): 18 to 25 versions, each
// the one before with a piece of the input put in. The delta after the whole history decodes, also
// after one whose last versions are given as deltas, and encoding after only the last
// `history_window` versions (as the CLI does, not opening older ones) gives the same delta.
fuzz_target!(|data: &[u8]| {
    let Some((&ctl, rest)) = data.split_first() else {
        return;
    };
    let count = 18 + usize::from(ctl % 8);
    let options = ndelta::Options::level(ctl / 8 % 4).threads(1);
    let piece = (rest.len() / count).max(1);
    let mut versions: Vec<Vec<u8>> = Vec::with_capacity(count);
    for chunk in rest.chunks(piece).take(count) {
        let mut v = versions.last().cloned().unwrap_or_default();
        let at = usize::from(chunk[0]) * v.len() / 256;
        v.splice(at..at, chunk.iter().copied());
        versions.push(v);
    }
    let Some((last, earlier)) = versions.split_last() else {
        return;
    };
    let whole: Vec<Version> = earlier.iter().map(|v| Version::Data(v)).collect();
    let delta = ndelta::encode_with(&whole, last, options).expect("versions given whole");
    assert_eq!(&ndelta::decode(&whole, &delta).expect("own delta must decode"), last);
    let skipped = whole.len().saturating_sub(ndelta::history_window(options));
    let windowed = ndelta::encode_with(&whole[skipped..], last, options).expect("versions given whole");
    assert!(windowed == delta, "the window's delta differs");
    assert_eq!(&ndelta::decode(&whole[skipped..], &delta).expect("own delta must decode"), last);
    // The last three earlier versions as deltas, each after the versions before it.
    let n = earlier.len();
    let deltas: Vec<Vec<u8>> = (n.saturating_sub(3)..n)
        .map(|k| ndelta::encode_with(&whole[..k], &earlier[k], options).expect("versions given whole"))
        .collect();
    let mixed: Vec<Version> = whole[..n.saturating_sub(3)]
        .iter()
        .cloned()
        .chain(deltas.iter().map(|d| Version::Delta(d)))
        .collect();
    assert_eq!(&ndelta::decode(&mixed, &delta).expect("own deltas must decode"), last);
    let _ = ndelta::decode_with(&mixed, rest, ndelta::DecodeOptions::default().max_output(1 << 24));
});
