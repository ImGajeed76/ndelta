//! Regression cases found while developing, plus replay of `fuzz/regress/*`.

#![allow(clippy::unwrap_used)]

/// A corrupt literal run long enough to overflow the literal count (decode fuzzer).
#[test]
fn overflowing_literal_run() {
    let mut delta = vec![
        // Coded header (separated layout, size difference zigzag 15), then the corrupt body.
        0xf6, 0x01, 0x9a, 0x00, 0x00, 0x56, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0xe6, 0xe6,
    ];
    delta.extend_from_slice(&[0xff; 61]);
    delta.extend_from_slice(&[0xe6; 9]);
    delta.extend_from_slice(&[0x00, 0x00, 0x68]);
    let pattern = b"fn main() { let x = 1; }\n";
    let base: Vec<u8> = pattern.iter().copied().cycle().take(4096).collect();
    for base in [&base[..], &[]] {
        assert_eq!(
            ndelta::decode_with(base, &delta, ndelta::DecodeOptions::default().max_output(1 << 24)),
            Err(ndelta::Error::Corrupt)
        );
    }
}

/// A level above 4 is never larger than a lower one from the default up (it tries those),
/// and level 2 never larger than level 1 unless it took level 0's delta, which it may for decode
/// speed. Level 4 parses once and tries no lower level: it may be larger than level 3 (on 924 of
/// 3,320 tuning history pairs, most of them deltas under 100 bytes).
#[test]
fn levels_above_the_default_are_never_larger() {
    let base: Vec<u8> = (0..60_000u32)
        .flat_map(|i| format!("line {} of {}\n", i * 7 % 1013, i % 97).into_bytes())
        .collect();
    let mut new = base.clone();
    new.splice(20_000..20_500, b"inserted text ".repeat(40));
    new.truncate(new.len() - 3_000);
    let size = |level| ndelta::encode_with(&base, &new, ndelta::Options::level(level)).len();
    let sizes: Vec<usize> = (3..=ndelta::Options::MAX_LEVEL).map(size).collect();
    assert!(sizes[2] <= sizes[0].min(sizes[1]) && sizes[3] <= sizes[2], "{sizes:?}");
    assert!(size(2) <= size(1) || size(2) == size(0), "{} {} {}", size(0), size(1), size(2));
}

#[cfg(feature = "std")]
fn packaged() -> bool {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml.orig").exists()
}

/// Every saved fuzzer regression seed in `fuzz/regress/` replays cleanly without panicking
/// (and round-trip/history seeds decode back identically).
#[cfg(feature = "std")]
#[test]
fn fuzz_regress_seeds_pass() {
    use ndelta::Version;
    if packaged() {
        eprintln!("skipping fuzz_regress_seeds_pass: fuzz/regress is excluded from packaged crate");
        return;
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/regress");
    assert!(root.is_dir(), "missing fuzz/regress at {}", root.display());
    let seeds = |sub: &str| -> Vec<(String, Vec<u8>)> {
        let mut out: Vec<_> = std::fs::read_dir(root.join(sub))
            .unwrap()
            .map(|e| {
                let p = e.unwrap().path();
                (p.file_name().unwrap().to_string_lossy().into_owned(), std::fs::read(&p).unwrap())
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        assert!(!out.is_empty(), "expected seeds in fuzz/regress/{sub}");
        out
    };

    let pattern = b"fn main() { let x = 1; }\n";
    let text_base: Vec<u8> = pattern.iter().copied().cycle().take(4096).collect();
    let opts = ndelta::DecodeOptions::default().max_output(1 << 24);
    for (name, data) in seeds("decode") {
        match ndelta::decode_with(&text_base, &data, opts) {
            Ok(whole) => {
                let mut streamed = Vec::new();
                ndelta::decode_stream(&text_base, &data[..], &mut streamed, opts).unwrap();
                assert_eq!(streamed, whole, "decode/{name}: stream differs");
            }
            Err(ndelta::Error::TooLarge) => {}
            Err(_) => {
                assert!(
                    ndelta::decode_stream(&text_base, &data[..], std::io::sink(), opts).is_err(),
                    "decode/{name}: stream accepted invalid delta"
                );
            }
        }
        let _ = ndelta::decode_with(b"", &data, opts);
    }

    for (name, data) in seeds("history") {
        let Some((&split, rest)) = data.split_first() else { continue };
        let quarter = rest.len() / 4;
        let first = usize::from(split) * quarter / 256;
        let v: [&[u8]; 4] = [&rest[..first], &rest[first..quarter * 2], &rest[quarter * 2..quarter * 3], &rest[quarter * 3..]];
        let whole: Vec<Version> = v[..3].iter().map(|d| Version::Data(d)).collect();
        let enc = ndelta::Options::level(split % 4);
        let delta = ndelta::encode_with(&whole[..], v[3], enc).unwrap();
        assert_eq!(ndelta::decode(&whole[..], &delta).unwrap(), v[3], "history/{name}");
        let d1 = ndelta::encode_with(&whole[..1], v[1], enc).unwrap();
        let d2 = ndelta::encode_with(&whole[..2], v[2], enc).unwrap();
        let mixed = [Version::Data(v[0]), Version::Delta(&d1), Version::Delta(&d2)];
        assert_eq!(ndelta::decode(&mixed[..], &delta).unwrap(), v[3], "history/{name} mixed");
        let _ = ndelta::decode_with(&whole[..], &data, opts);
        let _ = ndelta::decode_with(&[Version::Data(v[0]), Version::Delta(&data)][..], &delta, opts);
    }

    for (name, data) in seeds("roundtrip") {
        let Some((&split, rest)) = data.split_first() else { continue };
        let at = usize::from(split) * rest.len() / 256;
        let (base, new) = rest.split_at(at);
        for level in 0..=ndelta::Options::MAX_LEVEL {
            let delta = ndelta::encode_with(base, new, ndelta::Options::level(level));
            assert_eq!(ndelta::decode(base, &delta).unwrap(), new, "roundtrip/{name} level {level}");
        }
        let level = split % (ndelta::Options::MAX_LEVEL + 1);
        let mut delta = Vec::new();
        ndelta::encode_stream(base, new, new.len() as u64, &mut delta, ndelta::Options::level(level)).unwrap();
        let mut back = Vec::new();
        ndelta::decode_stream(base, &delta[..], &mut back, ndelta::DecodeOptions::default()).unwrap();
        assert_eq!(back, new, "roundtrip/{name} stream level {level}");
    }
}

