#![no_main]

use libfuzzer_sys::fuzz_target;
use ndelta::{Chain, DecodeOptions, Decoder, Options, Version};

mod oracle;

// The input is three versions. Pushed through a `Chain`, their deltas must read back through
// another and through a reused `Decoder`. The input as a hostile delta, and as a hostile
// history's delta, must not panic in `Chain::read`, `Chain::after`, `Decoder::decode_into` or
// `decode_stream`; where two of them decode the same delta they must agree.
fuzz_target!(|data: &[u8]| {
    let Some((&split, rest)) = data.split_first() else {
        return;
    };
    let third = rest.len() / 3;
    let v: [&[u8]; 3] = [&rest[..third], &rest[third..third * 2], &rest[third * 2..]];
    let options = Options::level(split % 4).threads(1);
    let limit = DecodeOptions::default().max_output(1 << 24);
    let mut writer = Chain::new(options);
    // The chain's encoder holds memory linear in the versions (C21: history cuts held 16 bytes a
    // byte of some data).
    let deltas: Vec<Vec<u8>> = oracle::encoding("chain", 1, (rest.len(), rest.len()), || v.iter().map(|version| writer.push(version)).collect());
    let mut reader = Chain::new(options);
    for (delta, version) in deltas.iter().zip(v) {
        assert_eq!(reader.read(delta, limit).expect("own chain delta must read"), version);
    }
    let mut decoder = Decoder::new();
    let mut out = Vec::new();
    let history = [Version::Data(v[0]), Version::Delta(&deltas[1])];
    decoder.decode_into(&history, &deltas[2], limit, &mut out).expect("own delta must decode");
    assert_eq!(out, v[2]);
    // A history with a hostile delta in it, read three ways.
    let hostile = [Version::Data(v[0]), Version::Delta(rest)];
    let in_memory = ndelta::decode_with(&hostile[..], &deltas[2], limit);
    let reused = decoder.decode_into(&hostile[..], &deltas[2], limit, &mut out).map(|()| out.clone());
    assert_eq!(in_memory, reused);
    if let Ok(mut after) = Chain::after(&hostile, options, limit) {
        let _ = after.read(rest, limit);
        let _ = after.push(v[2]);
    }
    let _ = reader.read(rest, limit);
    // A hostile delta after one version: in memory and streamed alike, and without a memory
    // limit within memory linear in them (C21).
    let _ = oracle::unlimited("chain", 2, (v[0].len(), rest.len(), 1 << 24), || ndelta::decode_with(v[0], rest, limit.threads(2)));
    let mut streamed = Vec::new();
    match ndelta::decode_with(v[0], rest, limit) {
        Ok(whole) => {
            ndelta::decode_stream(v[0], rest, &mut streamed, limit).expect("decodes in memory, so streamed too");
            assert!(whole == streamed, "streamed differs");
        }
        Err(ndelta::Error::TooLarge) => {}
        Err(_) => assert!(ndelta::decode_stream(v[0], rest, std::io::sink(), limit).is_err()),
    }
});
