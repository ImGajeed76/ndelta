//! `ndelta::inspect` and `Chain`'s accessors: what a delta needs and rebuilds without decoding
//! it, and what a chain keeps.

#![allow(clippy::unwrap_used)]

use ndelta::{Chain, DecodeOptions, Error, Options, Version};

fn text(len: usize, seed: u32) -> Vec<u8> {
    (0..).flat_map(|k: u32| format!("line {k:06}: {}\n", k.wrapping_mul(seed) % 1009).into_bytes()).take(len).collect()
}

#[test]
fn inspect_reports_what_decoding_needs() {
    let base = text(200_000, 7);
    let mut new = base.clone();
    new.splice(5000..5000, b"an inserted line\n".iter().copied());
    // One version, with and without a check value.
    for check in [false, true] {
        let delta = ndelta::encode_with(&base[..], &new, Options::level(3).check(check));
        let info = ndelta::inspect(base.len(), &delta).unwrap();
        assert_eq!(info.output_len, Some(new.len()));
        assert_eq!(info.output_len, ndelta::decoded_len(base.len(), &delta).ok());
        assert_eq!(info.versions_needed, 1);
        assert_eq!(info.checked, check);
        assert!(info.features.is_empty(), "{:?}", info.features);
    }
    // After a history: the versions it reads; its length needs them.
    let older = text(200_000, 11);
    let history = [Version::Data(&older), Version::Data(&base)];
    let mut newer = older.clone();
    newer.extend_from_slice(&new[..1000]);
    let delta = ndelta::encode(&history[..], &newer).unwrap();
    let info = ndelta::inspect(base.len(), &delta).unwrap();
    assert_eq!(info.versions_needed, 2);
    assert_eq!(info.output_len, None);
    assert_eq!(ndelta::decode(&history[..], &delta).unwrap(), newer);
    // Malformed: errors as `decoded_len`.
    assert_eq!(ndelta::inspect(0, &[0xf0, 1]), Err(Error::UnsupportedVersion));
    assert!(ndelta::inspect(base.len(), &[]).is_err());
}

#[cfg(feature = "containers")]
#[test]
fn inspect_names_the_features_a_decoder_needs() {
    let old = text(300_000, 5);
    let mut new = old.clone();
    new.splice(1000..1000, b"inserted words here".iter().copied());
    let gzip = |plain: &[u8]| {
        let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
        out.extend_from_slice(&ndelta_deflate::zlib::deflate(plain, ndelta_deflate::zlib::Settings::default()));
        out.extend_from_slice(&[0; 8]);
        out
    };
    let (base, target) = (gzip(&old), gzip(&new));
    let delta = ndelta::encode_with(&base[..], &target, Options::level(3));
    let info = ndelta::inspect(base.len(), &delta).unwrap();
    assert_eq!(info.features, vec!["containers"]);
    assert_eq!(info.output_len, Some(target.len()));
}

#[test]
fn chain_accessors_and_read_ref() {
    let options = Options::level(1).history_window(Some(2));
    let mut writer = Chain::new(options);
    assert!(writer.is_empty());
    assert_eq!(writer.len(), 0);
    assert_eq!(writer.latest(), None);
    assert_eq!(writer.options(), options);
    let versions: Vec<Vec<u8>> = (0..5u32).map(|k| text(20_000 + 100 * k as usize, 3 + k)).collect();
    let deltas: Vec<Vec<u8>> = versions.iter().map(|v| writer.push(v)).collect();
    assert_eq!(writer.latest(), Some(&versions[4][..]));
    // The latest and the window's two before it.
    assert_eq!(writer.len(), 3);
    let mut copied = Chain::new(options);
    let mut kept = Chain::new(options);
    for (delta, version) in deltas.iter().zip(&versions) {
        assert_eq!(copied.read(delta, DecodeOptions::new()).unwrap(), *version);
        assert_eq!(kept.read_ref(delta, DecodeOptions::new()).unwrap(), &version[..]);
        assert_eq!(kept.latest(), Some(&version[..]));
        assert_eq!(kept.len(), copied.len());
    }
    assert!(!kept.is_empty());
    assert_eq!(kept.len(), writer.len());
    // A failed read changes nothing.
    assert!(kept.read_ref(&[0xf0, 1], DecodeOptions::new()).is_err());
    assert_eq!(kept.latest(), Some(&versions[4][..]));
}
