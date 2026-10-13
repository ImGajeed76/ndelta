//! Delta compression built for text, usable for anything.
//!
//! ```
//! let base = b"fn main() {\n    println!(\"hello\");\n}\n";
//! let new = b"fn main() {\n    println!(\"hello, world\");\n}\n";
//! let delta = ndelta::encode(base, new);
//! assert_eq!(ndelta::decode(base, &delta).unwrap(), new);
//! ```

mod codec;
mod encode;
#[cfg(feature = "research")]
#[doc(hidden)]
pub use encode::stats;
mod model;
mod priors;
mod rans;
mod rc;
mod sa;
mod tune;

use std::fmt;

/// Reasons a delta can fail to decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The delta ended before the output was complete.
    Truncated,
    /// The delta is malformed or was made against a different base.
    Corrupt,
    /// The delta would produce more output than the caller allowed.
    TooLarge,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Truncated => "delta is truncated",
            Self::Corrupt => "delta is corrupt or does not match the base",
            Self::TooLarge => "delta output exceeds the allowed size",
        })
    }
}

impl std::error::Error for Error {}

pub(crate) fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        #[allow(clippy::cast_possible_truncation)]
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    #[allow(clippy::cast_possible_truncation)]
    out.push(value as u8);
}

pub(crate) fn read_varint(data: &[u8]) -> Result<(u64, usize), Error> {
    let mut value = 0u64;
    for (i, &byte) in data.iter().enumerate().take(10) {
        value |= u64::from(byte & 0x7f) << (7 * i);
        if byte & 0x80 == 0 {
            return Ok((value, i + 1));
        }
    }
    Err(Error::Truncated)
}

const MODE_CODED: u64 = 0b0;
const MODE_SPLICE: u64 = 0b01;
const MODE_INSERT_OR_REMOVE: u64 = 0b11;

/// Inserted bytes up to this length are always sent as a splice without trying the coder.
const SPLICE_ALWAYS: usize = 2;
/// A coded delta this much larger than the changed region falls back to a plain splice.
const STORED_MARGIN: usize = 16;
/// Above this length a splice is not even considered.
const SPLICE_MAX: usize = 4096;

fn header(out: &mut Vec<u8>, base: &[u8], new: &[u8], mode: u64) {
    header_with(out, base, new, mode, 0);
}

/// Writes the size difference and mode; coded deltas carry one more bit, `separated`.
fn header_with(out: &mut Vec<u8>, base: &[u8], new: &[u8], mode: u64, separated: u64) {
    let diff = i128::try_from(new.len()).unwrap_or(i128::MAX)
        - i128::try_from(base.len()).unwrap_or(i128::MAX);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let zigzag = ((diff << 1) ^ (diff >> 127)) as u64;
    write_varint(out, (zigzag << 2) | (separated << 1) | mode);
}

/// Encodes a single replaced region: everything outside it is unchanged.
fn splice(base: &[u8], new: &[u8], prefix: usize, suffix: usize) -> Vec<u8> {
    let removed = base.len() - prefix - suffix;
    let inserted = &new[prefix..new.len() - suffix];
    let mut out = Vec::with_capacity(inserted.len() + 16);
    if removed == 0 || inserted.is_empty() {
        header(&mut out, base, new, MODE_INSERT_OR_REMOVE);
        write_varint(&mut out, prefix as u64);
    } else {
        header(&mut out, base, new, MODE_SPLICE);
        write_varint(&mut out, prefix as u64);
        write_varint(&mut out, removed as u64);
    }
    out.extend_from_slice(inserted);
    out
}

/// Encoder settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    level: u8,
}

impl Options {
    /// Highest supported level.
    pub const MAX_LEVEL: u8 = encode::MAX_LEVEL;

    /// Effort from 1 (fastest) to [`Options::MAX_LEVEL`] (smallest deltas). Every level
    /// produces the same format, so the decoder does not need to know it.
    #[must_use]
    pub const fn level(level: u8) -> Self {
        Self { level }
    }
}

impl Default for Options {
    fn default() -> Self {
        Self::level(DEFAULT_LEVEL)
    }
}

const DEFAULT_LEVEL: u8 = 3;

/// The size of the data `delta` rebuilds from a base of `base_len` bytes, read from its header.
///
/// # Errors
///
/// Returns an error if the header is malformed.
pub fn decoded_len(base_len: usize, delta: &[u8]) -> Result<usize, Error> {
    let (head, _) = read_varint(delta)?;
    let zigzag = head >> 2;
    let diff = i128::from(zigzag >> 1) ^ -i128::from(zigzag & 1);
    let len = i128::try_from(base_len).map_err(|_| Error::Corrupt)? + diff;
    usize::try_from(len).map_err(|_| Error::Corrupt)
}

/// Encodes `new` as a delta against `base` at the default level.
#[must_use]
pub fn encode(base: &[u8], new: &[u8]) -> Vec<u8> {
    encode_with(base, new, Options::default())
}

/// Encodes `new` as a delta against `base` with the given options.
#[must_use]
pub fn encode_with(base: &[u8], new: &[u8], options: Options) -> Vec<u8> {
    let prefix = encode::match_len(base, new);
    let suffix = encode::common_suffix(&base[prefix..], &new[prefix..]);
    let inserted = new.len() - prefix - suffix;
    let simple = (inserted <= SPLICE_MAX && tune::get("NOSPLICE", 0) == 0)
        .then(|| splice(base, new, prefix, suffix));
    if let Some(simple) = &simple
        && inserted <= SPLICE_ALWAYS
    {
        return simple.clone();
    }
    let level =
        u8::try_from(tune::get("LEVEL", usize::from(options.level))).unwrap_or(DEFAULT_LEVEL);
    let (mut coded, separated) = encode::encode_into(
        base,
        new,
        Vec::with_capacity(16 + new.len() / 8),
        encode::Config::level(level),
    );
    let mut head = Vec::with_capacity(10);
    header_with(&mut head, base, new, MODE_CODED, u64::from(separated));
    coded.splice(0..0, head);
    match simple {
        Some(simple) if simple.len() <= coded.len() => simple,
        _ if coded.len() > inserted + STORED_MARGIN => {
            let stored = splice(base, new, prefix, suffix);
            if stored.len() < coded.len() {
                stored
            } else {
                coded
            }
        }
        _ => coded,
    }
}

/// Rebuilds the data a delta was made from, given the same `base`.
///
/// A few bytes of delta can describe gigabytes of output, as any compressed format can. For
/// deltas from untrusted sources use [`decode_with_limit`].
///
/// # Errors
///
/// Returns an error if the delta is malformed or does not belong to `base`.
pub fn decode(base: &[u8], delta: &[u8]) -> Result<Vec<u8>, Error> {
    decode_with_limit(base, delta, usize::MAX)
}

/// Like [`decode`], but refuses deltas that would produce more than `limit` bytes before
/// doing any work.
///
/// # Errors
///
/// Returns [`Error::TooLarge`] if the output would exceed `limit`, or another error if the
/// delta is malformed or does not belong to `base`.
pub fn decode_with_limit(base: &[u8], delta: &[u8], limit: usize) -> Result<Vec<u8>, Error> {
    let (head, mut used) = read_varint(delta)?;
    let mode = if head & 1 == MODE_CODED {
        MODE_CODED
    } else {
        head & 3
    };
    let separated = mode == MODE_CODED && head & 2 != 0;
    let zigzag = head >> 2;
    let diff = i128::from(zigzag >> 1) ^ -i128::from(zigzag & 1);
    let new_len = i128::try_from(base.len()).map_err(|_| Error::Corrupt)? + diff;
    let new_len = usize::try_from(new_len).map_err(|_| Error::Corrupt)?;
    if new_len > limit {
        return Err(Error::TooLarge);
    }
    match mode {
        MODE_CODED if separated => codec::decode_separated(base, &delta[used..], new_len),
        MODE_CODED => codec::decode(base, &delta[used..], new_len),
        MODE_SPLICE | MODE_INSERT_OR_REMOVE => {
            let (prefix, n) = read_varint(&delta[used..])?;
            used += n;
            let removed = if mode == MODE_SPLICE {
                let (removed, n) = read_varint(&delta[used..])?;
                used += n;
                removed
            } else {
                u64::try_from(-diff.min(0)).map_err(|_| Error::Corrupt)?
            };
            let prefix = usize::try_from(prefix).map_err(|_| Error::Corrupt)?;
            let removed = usize::try_from(removed).map_err(|_| Error::Corrupt)?;
            let inserted = &delta[used..];
            let tail = prefix
                .checked_add(removed)
                .filter(|&end| end <= base.len())
                .ok_or(Error::Corrupt)?;
            if prefix + inserted.len() + (base.len() - tail) != new_len {
                return Err(Error::Corrupt);
            }
            let mut out = Vec::with_capacity(new_len);
            out.extend_from_slice(&base[..prefix]);
            out.extend_from_slice(inserted);
            out.extend_from_slice(&base[tail..]);
            Ok(out)
        }
        _ => unreachable!("every two-bit mode with the low bit set is handled"),
    }
}
