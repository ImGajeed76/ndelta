//! `ndelta::inspect` reads its report from the delta's headers alone: the features it lists are
//! the same in every build (council round 2: Sol 1, Neon M1), a history layer's inner delta has
//! its headers checked as far as they read without the earlier versions (Sol 2), and `output_len`
//! is `None` for one of two reasons a caller can tell apart (Sol 3). Run in the default build and
//! in reduced ones (`--no-default-features`, `--no-default-features --features containers`).

#![allow(clippy::unwrap_used, clippy::cast_possible_truncation)]

use std::path::PathBuf;

use ndelta::Error;

fn frozen(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/frozen").join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Whether the frozen corpus is here (it is left out of the packaged crate).
fn corpus() -> bool {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/frozen/CASES").exists() && !PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml.orig").exists()
}

/// Every one-version case of the frozen corpus against the features it is stored as needing
/// (CASES): what `inspect` lists is needed, and what it leaves out is context mixing inside a
/// font or container layer only (the deltas inside those layers are not listed); outermost first.
/// (A streamed archive's entries hold container layers: `archive-stream-true.L3`.)
#[test]
fn listed_features_are_what_decoding_needs() {
    if !corpus() {
        eprintln!("skipped: the frozen corpus is not here");
        return;
    }
    let cases = String::from_utf8(frozen("CASES")).unwrap();
    let mut checked = 0;
    for line in cases.lines().filter(|l| !l.starts_with('#')) {
        let f: Vec<&str> = line.split('\t').collect();
        if f[1] != "one" || !(f[4].starts_with("new=") || f[4].starts_with("sha256=")) {
            continue;
        }
        let base_len = if f[2] == "-" { 0 } else { stored(f[2]).len() };
        let delta = stored(f[3]);
        let needs: Vec<&str> = if f[5] == "-" { Vec::new() } else { f[5].split(',').collect() };
        let info = ndelta::inspect(base_len, &delta).unwrap_or_else(|e| panic!("{}: {e:?}", f[0]));
        let listed = &info.features;
        for feature in listed {
            assert!(needs.contains(feature), "{}: lists {feature}, needs {needs:?}", f[0]);
        }
        assert!(listed.iter().enumerate().all(|(k, x)| !listed[..k].contains(x)), "{}: {listed:?}", f[0]);
        for need in &needs {
            let inside = *need == "cm" && (listed.contains(&"fonts") || listed.contains(&"containers"));
            assert!(listed.contains(need) || inside, "{}: needs {need}, lists {listed:?}", f[0]);
        }
        // Outermost first: a container's own feature before what its scan names, filter 10's before
        // the core delta's context mixing.
        for (outer, inner) in [("containers", "xz"), ("containers", "zstd"), ("containers", "corrections"), ("jvm", "cm"), ("words", "cm")] {
            if let (Some(o), Some(i)) = (listed.iter().position(|x| *x == outer), listed.iter().position(|x| *x == inner)) {
                assert!(o < i, "{}: {listed:?}", f[0]);
            }
        }
        checked += 1;
    }
    assert!(checked > 250, "{checked} cases");
}

fn stored(name: &str) -> Vec<u8> {
    let bytes = frozen(name);
    if std::path::Path::new(name).extension().is_some_and(|e| e == "z") { inflate_zlib(&bytes) } else { bytes }
}

/// A zlib stream's data (the corpus keeps large inputs compressed; inflated by `miniz_oxide`,
/// not by this crate, as the frozen corpus's own test does).
fn inflate_zlib(data: &[u8]) -> Vec<u8> {
    miniz_oxide::inflate::decompress_to_vec_zlib(data).unwrap()
}

/// A container delta's header whose scan names `flags` (xz 1, zlib 8, corrections 16, following
/// 32, zstd 64), with a manifest entry of a kind each flag allows (and those of corrections and
/// following need), then a core delta: a header every build reads as far as it can.
fn container(flags: u8) -> Vec<u8> {
    let kinds: Vec<u8> = [(1, 1), (8, 3), (16, 5), (32, 7), (64, 9)].iter().filter(|&&(f, _)| flags & f != 0).map(|&(_, k)| k).collect();
    let mut delta = vec![0x40, flags, 0, kinds.len() as u8];
    for kind in kinds {
        // Gap 0, the kind, plain length 0, corrections 0.
        delta.extend_from_slice(&[0, kind, 0, 0]);
    }
    delta.push(0x02);
    delta
}

/// The scan's flags are the container header's: listed after `containers`, in every build, also
/// below a history reference and inside filter 5, in the order xz, zstd, corrections.
#[test]
fn a_container_lists_what_its_scan_names() {
    for (flags, scan) in [
        (0x08, &[][..]),
        (0x09, &["xz"][..]),
        (0x48, &["zstd"]),
        (0x18, &["corrections"]),
        (0x28, &["corrections"]),
        (0x79, &["xz", "zstd", "corrections"]),
    ] {
        let expected: Vec<&str> = ["containers"].iter().chain(scan).copied().collect();
        let info = ndelta::inspect(0, &container(flags)).unwrap_or_else(|e| panic!("flags {flags:#x}: {e:?}"));
        assert_eq!(info.features, expected, "flags {flags:#x}");
        assert_eq!(info.versions_needed, 1);
        assert_eq!(info.output_len.is_none(), !cfg!(feature = "containers") || scan.iter().any(|f| !built(f)), "flags {flags:#x}");
        // Below a history reference (the version two back): the same features, the versions.
        let after = ndelta::inspect(0, &[&[0x04][..], &container(flags)].concat()).unwrap();
        assert_eq!((after.features, after.versions_needed, after.output_len), (expected.clone(), 2, None), "flags {flags:#x}");
        // Inside filter 5 (one map: stream 0, class maps of no bytes).
        let remapped = [&[0x20u8, 5, 1, 0, 1, 0][..], &container(flags)].concat();
        let mut with_jvm = vec!["containers", "jvm"];
        with_jvm.extend_from_slice(scan);
        assert_eq!(ndelta::inspect(0, &remapped).map(|i| i.features), Ok(with_jvm), "flags {flags:#x}");
    }
}

/// A core delta whose separated layout codes literals by context mixing lists `cm`, in every
/// build: whole, as a segment, inside the word layer, below a filter and a history reference.
#[test]
fn context_mixing_is_listed() {
    // Size difference 0, separated layout; mode 7 with the mixed model and context mixing
    // (models 0x11): 0x11 << 3 | 7.
    let mixed = [0x06u8, 0x8f, 0x01];
    let plain = [0x06u8, 0x07 | 1 << 3];
    assert_eq!(ndelta::inspect(0, &mixed).unwrap().features, ["cm"]);
    assert_eq!(ndelta::inspect(0, &plain).unwrap().features, Vec::<&str>::new());
    // Segmented (layout 2) of 1 byte: segments of 2^20 (log 20), one at cursor 0, separated, its
    // body the mode header (word: its length << 2 | layout 1).
    let segmented = |body: &[u8]| [&[0x2au8, 20, 0, (body.len() as u8) << 2 | 1][..], body].concat();
    assert_eq!(ndelta::inspect(0, &segmented(&mixed[1..])).unwrap().features, ["cm"]);
    assert_eq!(ndelta::inspect(0, &segmented(&plain[1..])).unwrap().features, Vec::<&str>::new());
    // The word layer's core delta (size difference 0, then the inner delta).
    assert_eq!(ndelta::inspect(0, &[&[0xa0u8, 0][..], &mixed].concat()).unwrap().features, ["words", "cm"]);
    // Below a history reference.
    assert_eq!(ndelta::inspect(0, &[&[0x04u8][..], &mixed].concat()).unwrap().features, ["cm"]);
    // A level-6 delta of the stored text pair (`tests/data/cm-level6.delta`, made with `cm`).
    let data = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    if let (Ok(base), Ok(delta)) = (std::fs::read(data.join("cm-base.txt")), std::fs::read(data.join("cm-level6.delta"))) {
        let info = ndelta::inspect(base.len(), &delta).unwrap();
        assert!(info.features.contains(&"cm"), "{:?}", info.features);
        if !cfg!(feature = "cm") {
            assert_eq!(ndelta::decode(&base[..], &delta), Err(Error::MissingFeature("cm")));
        }
    }
}

/// Below a history layer the base is another version, of a length not known here: the inner
/// delta's headers are still checked as far as they read without it, and what they refuse is
/// refused (the decoders refuse it the same once they have the versions).
#[test]
fn headers_below_a_history_layer_are_checked() {
    // The version two back (reference byte 0x04), then the inner delta.
    let after = |inner: &[u8]| [&[0x04u8][..], inner].concat();
    let older = b"the version two back".to_vec();
    let history = [ndelta::Version::Data(&older), ndelta::Version::Data(b"the version before")];
    for (inner, refused) in [
        // A core header cut short in its varint.
        (&[0x86u8][..], Some(Error::Truncated)),
        // A filter number kept for later versions.
        (&[0x20, 15, 0x06][..], Some(Error::UnsupportedVersion)),
        // A first byte kept for later versions.
        (&[0xf0, 1][..], Some(Error::UnsupportedVersion)),
        // Level 0 cut short in its size difference.
        (&[0x50, 0x80][..], Some(Error::Truncated)),
        // The zstd-after tag with no frame (Sol 2's example): refused where zstd is built in.
        (&[0x90][..], cfg!(feature = "zstd").then_some(Error::Corrupt)),
        // A container header cut short after its flags: refused where containers are built in.
        (&[0x40, 0x08][..], cfg!(feature = "containers").then_some(Error::Truncated)),
        // A core header that reads: described.
        (&[0x06][..], None),
    ] {
        let delta = after(inner);
        let got = ndelta::inspect(older.len(), &delta);
        match refused {
            Some(e) => {
                assert_eq!(got, Err(e), "{inner:x?}");
                assert!(ndelta::decode(&history[..], &delta).is_err(), "{inner:x?}: the decoder refuses it too");
            }
            None => assert_eq!(got.map(|i| (i.versions_needed, i.output_len)), Ok((2, None)), "{inner:x?}"),
        }
    }
    // A reference alone: the new data is that version.
    assert_eq!(ndelta::inspect(0, &[0x04]).map(|i| i.versions_needed), Ok(2));
}

/// `output_len` is `None` where the delta reads earlier versions (`versions_needed` above 1), or
/// else where this build leaves out a feature it lists; otherwise it is `decoded_len`'s.
#[test]
fn an_unknown_length_says_why() {
    let deltas: [&[u8]; 6] = [&container(0x08), &container(0x09), &container(0x79), &[0x04, 0x06], &[0x90, 0x28, 0xb5, 0x2f, 0xfd, 0x20, 0x00, 0x01, 0x00, 0x00], &[0x06, 0x8f, 0x01]];
    for delta in deltas {
        let info = ndelta::inspect(0, delta).unwrap_or_else(|e| panic!("{delta:x?}: {e:?}"));
        let lacking = info.features.iter().any(|f| !built(f));
        match info.output_len {
            Some(n) => assert_eq!((Ok(n), info.versions_needed, lacking), (ndelta::decoded_len(0, delta), 1, false), "{delta:x?}"),
            None if info.versions_needed > 1 => assert!(matches!(ndelta::decoded_len(0, delta), Err(Error::NeedsEarlier(_))), "{delta:x?}"),
            None => {
                assert!(lacking, "{delta:x?}: {info:?}");
                assert!(matches!(ndelta::decoded_len(0, delta), Err(Error::MissingFeature(_))), "{delta:x?}");
            }
        }
    }
}

/// Whether this build has the Cargo feature `name` (`cm` counts as built: no length is read
/// through it).
fn built(name: &str) -> bool {
    let features = [
        ("containers", cfg!(feature = "containers")),
        ("zstd", cfg!(feature = "zstd")),
        ("xz", cfg!(feature = "xz")),
        ("corrections", cfg!(feature = "corrections")),
        ("fonts", cfg!(feature = "fonts")),
        ("base64", cfg!(feature = "base64")),
        ("words", cfg!(feature = "words")),
        ("jvm", cfg!(feature = "jvm")),
    ];
    features.iter().all(|&(feature, on)| feature != name || on)
}
