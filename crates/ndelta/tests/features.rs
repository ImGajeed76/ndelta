//! Feature-gating (`Error::MissingFeature`) and `no_std` / `std` byte-identity tests.
//!
//! Designed to compile and pass under any Cargo feature subset (including `--no-default-features`
//! and `--no-default-features --features containers`).

#![allow(clippy::unwrap_used, clippy::cast_possible_truncation)]

use std::path::PathBuf;

fn packaged() -> bool {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml.orig").exists()
}

fn frozen(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/frozen").join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn golden(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/golden").join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Each optional Cargo feature must report `Error::MissingFeature("<name>")` when compiled out,
/// and decode cleanly when all features it needs are compiled in.
#[test]
#[allow(clippy::too_many_lines)]
fn missing_feature_errors_match_disabled_features() {
    struct Case {
        name: &'static str,
        base: Vec<u8>,
        delta: Vec<u8>,
        expected: Option<Vec<u8>>,
        needs: &'static [(&'static str, bool)],
        /// Whether `decoded_len` also reports `MissingFeature` (header-level feature gate).
        len_missing: Option<&'static str>,
    }

    if packaged() {
        eprintln!("skipping missing_feature_errors_match_disabled_features: tests/data/frozen and tests/data/golden are excluded from packaged crate");
        return;
    }

    let cases = [
        Case {
            name: "pdf.L2 (containers+corrections)",
            base: frozen("x-fc0067f664d2a886"),
            delta: frozen("pdf.L2.delta"),
            expected: Some(frozen("x-4280a8bc2597249f")),
            needs: &[("containers", cfg!(feature = "containers")), ("corrections", cfg!(feature = "corrections"))],
            len_missing: (!cfg!(feature = "containers")).then_some("containers"),
        },
        Case {
            name: "xz.L6 (containers+xz)",
            base: frozen("x-4c138dba0ffa89ea"),
            delta: frozen("xz.L6.delta"),
            expected: Some(frozen("x-ff0f20211ea24547")),
            needs: &[("containers", cfg!(feature = "containers")), ("xz", cfg!(feature = "xz"))],
            len_missing: (!cfg!(feature = "containers")).then_some("containers"),
        },
        Case {
            name: "zstd.L2 (containers+zstd)",
            base: frozen("x-6fef2a20b5158c1e"),
            delta: frozen("zstd.L2.delta"),
            expected: Some(frozen("x-77157382f0121b58")),
            needs: &[("containers", cfg!(feature = "containers")), ("zstd", cfg!(feature = "zstd"))],
            len_missing: (!cfg!(feature = "containers")).then_some("containers"),
        },
        Case {
            name: "zstd-after header (zstd)",
            base: Vec::new(),
            delta: vec![0x90, 0x28, 0xb5, 0x2f, 0xfd, 0x20, 0x00, 0x01, 0x00, 0x00],
            expected: Some(Vec::new()),
            needs: &[("zstd", cfg!(feature = "zstd"))],
            len_missing: (!cfg!(feature = "zstd")).then_some("zstd"),
        },
        Case {
            name: "font-few-3.L4 (fonts)",
            base: frozen("x-1a73d289914b87ea"),
            delta: frozen("font-few-3.L4.delta"),
            expected: Some(frozen("x-5f9fa08cf6d13ebc")),
            needs: &[("fonts", cfg!(feature = "fonts"))],
            len_missing: (!cfg!(feature = "fonts")).then_some("fonts"),
        },
        Case {
            name: "base64-one-line-shifted.L2 (base64)",
            base: frozen("x-820876c24c264294"),
            delta: frozen("base64-one-line-shifted.L2.delta"),
            expected: Some(frozen("x-43c7702537f6866d")),
            needs: &[("base64", cfg!(feature = "base64"))],
            len_missing: (!cfg!(feature = "base64")).then_some("base64"),
        },
        Case {
            name: "empty-base.L6 (cm)",
            base: frozen("x-e3b0c44298fc1c14"),
            delta: frozen("empty-base.L6.delta"),
            expected: Some(frozen("x-dc516da7304c6b66")),
            needs: &[("cm", cfg!(feature = "cm"))],
            len_missing: None,
        },
        Case {
            name: "golden/dex-3.delta (jvm)",
            base: Vec::new(),
            delta: golden("dex-3.delta"),
            expected: None,
            needs: &[("jvm", cfg!(feature = "jvm"))],
            len_missing: None,
        },
        Case {
            name: "golden/words-alone-5.delta (words)",
            base: Vec::new(),
            delta: golden("words-alone-5.delta"),
            expected: None,
            needs: &[("words", cfg!(feature = "words"))],
            len_missing: (!cfg!(feature = "words")).then_some("words"),
        },
    ];

    for case in &cases {
        let missing: Vec<&str> = case.needs.iter().filter(|&&(_, on)| !on).map(|&(f, _)| f).collect();
        let got = ndelta::decode(&case.base, &case.delta);
        if !missing.is_empty() {
            assert!(
                matches!(got, Err(ndelta::Error::MissingFeature(f)) if missing.contains(&f)),
                "{}: expected MissingFeature({missing:?}), got {got:?}",
                case.name
            );
            if let Some(expected_len_feat) = case.len_missing {
                assert_eq!(
                    ndelta::decoded_len(case.base.len(), &case.delta),
                    Err(ndelta::Error::MissingFeature(expected_len_feat)),
                    "{}: decoded_len",
                    case.name
                );
            }
            if let Ok((_, features, _)) = ndelta::describe(case.base.len(), &case.delta) {
                for &feat in &missing {
                    if feat != "cm" && feat != "corrections" && feat != "xz" && feat != "zstd" {
                        assert!(features.contains(&feat), "{}: describe missing {feat} in {features:?}", case.name);
                    }
                }
            }
        } else if let Some(expected) = &case.expected {
            assert_eq!(got.as_ref().unwrap(), expected, "{}: decode mismatch", case.name);
        } else {
            assert!(
                !matches!(got, Err(ndelta::Error::MissingFeature(_))),
                "{}: unexpected MissingFeature when all features enabled: {got:?}",
                case.name
            );
        }
    }
}

/// `no_std` (and any feature subset) must produce byte-identical core deltas to `std` across
/// levels 0..=5, verified directly against the stored `tests/data/golden` deltas.
#[test]
fn encode_matches_std_golden_deltas_without_std() {
    let words = ["let", "value", "count", "fn", "return", "if", "else", "result", "name", "index", "{", "}", "=", ";"];
    let mut state = 1u64;
    let mut text_base = Vec::new();
    for _ in 0..700 {
        for _ in 0..6 {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            text_base.extend_from_slice(words[(state >> 40) as usize % words.len()].as_bytes());
            text_base.push(b' ');
        }
        text_base.push(b'\n');
    }
    let mut text_edits = text_base.clone();
    for at in [800, 4000, 9000, 15000] {
        text_edits.splice(at..at + 12, b"edited words".iter().copied());
    }

    let mut bstate = 3u64;
    let bin_base: Vec<u8> = (0usize..30_000)
        .map(|i| {
            bstate = bstate.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            if i % 8 < 4 { ((i / 8) >> (8 * (i % 8))) as u8 } else { (bstate >> 56) as u8 }
        })
        .collect();
    let mut bin_new = bin_base.clone();
    for k in (0..bin_new.len()).step_by(997) {
        bin_new[k] ^= 0x55;
    }
    let mut bstate2 = 4u64;
    bin_new.extend((0usize..2000).map(|i| {
        bstate2 = bstate2.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        if i % 8 < 4 { ((i / 8) >> (8 * (i % 8))) as u8 } else { (bstate2 >> 56) as u8 }
    }));

    let is_packaged = packaged();
    if is_packaged {
        eprintln!("skipping golden delta comparison in encode_matches_std_golden_deltas_without_std: tests/data/golden is excluded from packaged crate");
    }
    for (name, base, new) in [("edits", &text_base, &text_edits), ("binary", &bin_base, &bin_new)] {
        for level in 0..=5 {
            let delta = ndelta::encode_with(base, new, ndelta::Options::level(level).threads(1));
            if !is_packaged {
                let stored = golden(&format!("{name}-{level}.delta"));
                assert_eq!(delta, stored, "{name}-{level}: no_std/feature-subset delta diverged from std golden");
            }
            assert_eq!(ndelta::decode(base, &delta).unwrap(), *new, "{name}-{level}: round-trip");
        }
    }
}
