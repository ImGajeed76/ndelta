//! `inspect` below a history layer: the inner delta's headers are checked as far as they read
//! without the earlier versions, the core delta inside a word layer too (council round 3: Sol M4),
//! and a history layer (`0x08`) with no inner delta at all is refused as its decoder refuses it:
//! only a reference byte stands alone, meaning that version unchanged (Neon L1). A history layer
//! naming only the version just before is not an accepted form (Opus L1: refused everywhere).

#![allow(clippy::unwrap_used)]

use ndelta::Error;

fn base() -> Vec<u8> {
    b"some base text, long enough\n".repeat(20)
}

#[cfg(feature = "words")]
#[test]
fn a_word_layers_core_header_below_a_history_layer() {
    // A word layer (size difference 0) around a core delta whose header ends inside a varint.
    let words_cut = [0xA0, 0, 0x82];
    for history in [&[0x04][..], &[0x08, 2, 1, 0]] {
        let delta = [history, &words_cut].concat();
        assert_eq!(ndelta::inspect(560, &delta), Err(Error::Truncated), "{delta:02x?}");
    }
    // A whole core delta there: described.
    let (base, new) = (base(), [&base()[..], b"more\n"].concat());
    let delta = [&[0x04, 0xA0, 0][..], &ndelta::encode(&base, &new)].concat();
    let info = ndelta::inspect(base.len(), &delta).unwrap();
    assert_eq!((info.output_len, info.versions_needed, info.features), (None, 2, vec!["words"]));
}

#[test]
fn a_history_layer_without_its_inner_delta() {
    for delta in [&[0x08, 2, 0, 0][..], &[0x08, 1, 33], &[0x08, 3, 0, 4, 9]] {
        assert_eq!(ndelta::inspect(100, delta), Err(Error::Truncated), "{delta:02x?}");
    }
    // A reference byte alone: that version unchanged.
    let info = ndelta::inspect(100, &[0x04]).unwrap();
    assert_eq!((info.output_len, info.versions_needed), (None, 2));
    // And as the decoder answers, given the versions.
    let base = base();
    let versions = [ndelta::Version::Data(&base), ndelta::Version::Data(&base)];
    assert_eq!(ndelta::decode(&versions[..], &[0x08, 2, 0, 0]), Err(Error::Truncated));
    assert_eq!(ndelta::decode(&versions[..], &[0x04]).unwrap(), base);
}

#[test]
fn a_history_layer_naming_only_the_version_before_is_refused() {
    let (base, new) = (base(), [&base()[..], b"more\n"].concat());
    let delta = [&[0x08, 1, 0][..], &ndelta::encode(&base, &new)].concat();
    assert_eq!(ndelta::inspect(base.len(), &delta), Err(Error::Corrupt));
    assert_eq!(ndelta::decoded_len(base.len(), &delta), Err(Error::Corrupt));
    assert_eq!(ndelta::decode(&base, &delta), Err(Error::Corrupt));
}
