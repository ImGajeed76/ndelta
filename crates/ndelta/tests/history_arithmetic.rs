//! A history's deltas are read before they are decoded: the versions they name and the lengths
//! their headers declare. Both come from the delta, so they may be as large as a `usize` holds: a
//! delta inside the history naming a version `usize::MAX` back, and lengths that sum past a
//! `usize` where a later delta names several such versions. Neither panics (with overflow checks)
//! or wraps: the version count is reported as the most a `usize` holds, and lengths that do not
//! add up are taken as unknown (council round 3: Sol M3).

#![cfg(feature = "std")]
#![allow(clippy::unwrap_used)]

use ndelta::{Chain, DecodeOptions, Error, Options, Version};

const HISTORY_BYTE: u8 = 0x08;
const RAW_BYTE: u8 = 0x50;

fn varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(u8::try_from(v & 0x7f).unwrap() | 0x80);
        v >>= 7;
    }
    out.push(u8::try_from(v).unwrap());
}

/// A history layer naming the versions `gaps` give (the first: how far back less one; then the
/// distance from the one before less one), around `inner`.
fn history(gaps: &[u64], inner: &[u8]) -> Vec<u8> {
    let mut out = vec![HISTORY_BYTE];
    varint(&mut out, gaps.len() as u64);
    for &g in gaps {
        varint(&mut out, g);
    }
    out.extend_from_slice(inner);
    out
}

/// A level-0 delta's header declaring `grow` bytes more than its base (no operations).
fn raw_header(grow: usize) -> Vec<u8> {
    let mut out = vec![RAW_BYTE];
    varint(&mut out, 2 * grow as u64);
    out
}

#[test]
fn a_version_usize_max_back_inside_the_history() {
    let (v0, v1, v2) = (b"version zero".to_vec(), b"version one".to_vec(), b"version two".to_vec());
    // The second version's delta names one version `usize::MAX` back (and wraps its delta).
    let d1 = history(&[usize::MAX as u64 - 1], &ndelta::encode(&v0, &v1));
    let given = [Version::Data(&v0), Version::Delta(&d1)];
    let top = ndelta::encode(&v1, &v2);
    assert_eq!(ndelta::decode(&given[..], &top), Err(Error::NeedsEarlier(usize::MAX)));
    assert!(matches!(Chain::after(&given, Options::level(1), DecodeOptions::default()), Err(Error::NeedsEarlier(usize::MAX))));
    // One less: the exact count (the given versions, and the one it names beyond them).
    let d1 = history(&[usize::MAX as u64 - 2], &ndelta::encode(&v0, &v1));
    let given = [Version::Data(&v0), Version::Delta(&d1)];
    assert_eq!(ndelta::decode(&given[..], &top), Err(Error::NeedsEarlier(usize::MAX)));
    let d1 = history(&[usize::MAX as u64 - 3], &ndelta::encode(&v0, &v1));
    let given = [Version::Data(&v0), Version::Delta(&d1)];
    assert_eq!(ndelta::decode(&given[..], &top), Err(Error::NeedsEarlier(usize::MAX - 1)));
}

#[test]
fn declared_lengths_that_sum_past_a_usize() {
    // The first version declares a quarter of the address space, the next the same, and each
    // after names all before it: their lengths sum to the whole address space by the fourth.
    let quarter = (usize::MAX >> 2) + 1;
    let deltas = [raw_header(quarter), raw_header(0), history(&[0, 0], &raw_header(0)), history(&[0, 0, 0], &raw_header(0))];
    let given: Vec<Version> = deltas.iter().map(|d| Version::Delta(d)).collect();
    let options = Options::level(1);
    assert!(Chain::after(&given, options, DecodeOptions::default().max_memory(Some(1 << 20))).is_err());
    assert!(ndelta::encode_with(&given[..], b"new", options).is_err());
    let top = ndelta::encode(b"", b"new");
    assert!(ndelta::decode_with(&given[..], &top, DecodeOptions::default().max_memory(Some(1 << 20))).is_err());
}
