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
mod model;
mod rc;
mod tune;

use std::fmt;

/// Reasons a delta can fail to decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The delta ended before the output was complete.
    Truncated,
    /// The delta is malformed or was made against a different base.
    Corrupt,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Truncated => "delta is truncated",
            Self::Corrupt => "delta is corrupt or does not match the base",
        })
    }
}

impl std::error::Error for Error {}

fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        #[allow(clippy::cast_possible_truncation)]
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    #[allow(clippy::cast_possible_truncation)]
    out.push(value as u8);
}

fn read_varint(data: &[u8]) -> Result<(u64, usize), Error> {
    let mut value = 0u64;
    for (i, &byte) in data.iter().enumerate().take(10) {
        value |= u64::from(byte & 0x7f) << (7 * i);
        if byte & 0x80 == 0 {
            return Ok((value, i + 1));
        }
    }
    Err(Error::Truncated)
}

/// Encodes `new` as a delta against `base`.
#[must_use]
pub fn encode(base: &[u8], new: &[u8]) -> Vec<u8> {
    let diff = i128::try_from(new.len()).unwrap_or(i128::MAX)
        - i128::try_from(base.len()).unwrap_or(i128::MAX);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let zigzag = ((diff << 1) ^ (diff >> 127)) as u64;
    let mut out = Vec::with_capacity(16 + new.len() / 8);
    write_varint(&mut out, zigzag);
    encode::encode_into(base, new, out)
}

/// Rebuilds the data a delta was made from, given the same `base`.
///
/// # Errors
///
/// Returns an error if the delta is malformed or does not belong to `base`.
pub fn decode(base: &[u8], delta: &[u8]) -> Result<Vec<u8>, Error> {
    let (zigzag, used) = read_varint(delta)?;
    let diff = i128::from(zigzag >> 1) ^ -i128::from(zigzag & 1);
    let new_len = i128::try_from(base.len()).map_err(|_| Error::Corrupt)? + diff;
    let new_len = usize::try_from(new_len).map_err(|_| Error::Corrupt)?;
    codec::decode(base, &delta[used..], new_len)
}
