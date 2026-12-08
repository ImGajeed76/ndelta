//! The check value of a delta, where asked for ([`crate::Options::check`]): the low 32 bits of
//! XXH64 (seed 0) of the data it rebuilds, after the delta, behind its own first byte
//! (FORMAT.md, "Checked deltas"). The same value zstd frames carry as their content checksum;
//! about 19 GB/s on one core, 0.05 ms a MB of output.
#![allow(clippy::disallowed_methods)] // C21 roll-out: this module's growth is not yet through crate::grow

use crate::Error;
use crate::prelude::*;

/// First byte of a checked delta: then the delta (any other, from its first byte), then the
/// check value (4 bytes, little-endian).
pub(crate) const CHECK_BYTE: u8 = 0xB0;

/// Bytes of the check value.
pub(crate) const CHECK_LEN: usize = 4;

const P1: u64 = 0x9E37_79B1_85EB_CA87;
const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
const P3: u64 = 0x1656_67B1_9E37_79F9;
const P4: u64 = 0x85EB_CA77_C2B2_AE63;
const P5: u64 = 0x27D4_EB2F_1656_67C5;

#[inline]
fn round(acc: u64, lane: u64) -> u64 {
    acc.wrapping_add(lane.wrapping_mul(P2)).rotate_left(31).wrapping_mul(P1)
}

fn merge(acc: u64, v: u64) -> u64 {
    (acc ^ round(0, v)).wrapping_mul(P1).wrapping_add(P4)
}

/// XXH64 with seed 0 over data given in pieces.
#[derive(Clone)]
pub(crate) struct Hasher {
    lanes: [u64; 4],
    held: [u8; 32],
    held_len: usize,
    total: u64,
}

impl Default for Hasher {
    fn default() -> Self {
        Self { lanes: [P1.wrapping_add(P2), P2, 0, P1.wrapping_neg()], held: [0; 32], held_len: 0, total: 0 }
    }
}

impl Hasher {
    fn stripe(&mut self, s: &[u8; 32]) {
        let (words, _) = s.as_chunks::<8>();
        for (lane, w) in self.lanes.iter_mut().zip(words) {
            *lane = round(*lane, u64::from_le_bytes(*w));
        }
    }

    pub(crate) fn update(&mut self, mut data: &[u8]) {
        self.total += data.len() as u64;
        if self.held_len > 0 {
            let take = (32 - self.held_len).min(data.len());
            self.held[self.held_len..self.held_len + take].copy_from_slice(&data[..take]);
            self.held_len += take;
            data = &data[take..];
            if self.held_len < 32 {
                return;
            }
            let held = self.held;
            self.stripe(&held);
            self.held_len = 0;
        }
        let (stripes, rest) = data.as_chunks::<32>();
        // The four lanes in locals: the compiler keeps them in registers.
        let mut v = self.lanes;
        for s in stripes {
            let (words, _) = s.as_chunks::<8>();
            for (lane, w) in v.iter_mut().zip(words) {
                *lane = round(*lane, u64::from_le_bytes(*w));
            }
        }
        self.lanes = v;
        self.held[..rest.len()].copy_from_slice(rest);
        self.held_len = rest.len();
    }

    /// The check value: XXH64's low 32 bits.
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn finish(&self) -> u32 {
        let v = self.lanes;
        let mut h = if self.total >= 32 {
            let h = v[0].rotate_left(1).wrapping_add(v[1].rotate_left(7)).wrapping_add(v[2].rotate_left(12)).wrapping_add(v[3].rotate_left(18));
            v.iter().fold(h, |h, &lane| merge(h, lane))
        } else {
            P5
        };
        h = h.wrapping_add(self.total);
        let mut rest = &self.held[..self.held_len];
        while let Some((w, more)) = rest.split_first_chunk::<8>() {
            h = (h ^ round(0, u64::from_le_bytes(*w))).rotate_left(27).wrapping_mul(P1).wrapping_add(P4);
            rest = more;
        }
        if let Some((w, more)) = rest.split_first_chunk::<4>() {
            h = (h ^ u64::from(u32::from_le_bytes(*w)).wrapping_mul(P1)).rotate_left(23).wrapping_mul(P2).wrapping_add(P3);
            rest = more;
        }
        for &b in rest {
            h = (h ^ u64::from(b).wrapping_mul(P5)).rotate_left(11).wrapping_mul(P1);
        }
        h ^= h >> 33;
        h = h.wrapping_mul(P2);
        h ^= h >> 29;
        h = h.wrapping_mul(P3);
        (h ^ (h >> 32)) as u32
    }
}

/// The check value of `data`.
pub(crate) fn of(data: &[u8]) -> u32 {
    let mut h = Hasher::default();
    h.update(data);
    h.finish()
}

/// A delta's inner delta and the check value after it, if it is a checked delta; a checked
/// delta inside one is corrupt.
pub(crate) fn split(delta: &[u8]) -> Result<(&[u8], Option<u32>), Error> {
    let Some((&CHECK_BYTE, rest)) = delta.split_first() else {
        return Ok((delta, None));
    };
    let (inner, check) = rest.split_last_chunk::<CHECK_LEN>().ok_or(Error::Truncated)?;
    if inner.first() == Some(&CHECK_BYTE) {
        return Err(Error::Corrupt);
    }
    trace!("tag", u64::from(CHECK_BYTE));
    Ok((inner, Some(u32::from_le_bytes(*check))))
}

/// Whether `data` is what a delta with the check value `check` (if any) rebuilds.
pub(crate) fn verify(check: Option<u32>, data: &[u8]) -> Result<(), Error> {
    match check {
        Some(check) if of(data) != check => Err(Error::Mismatch),
        _ => Ok(()),
    }
}

/// `delta` of `new` as a checked delta, if `options` ask for one.
pub(crate) fn wrap(delta: Vec<u8>, new: &[u8], options: crate::Options) -> Vec<u8> {
    // Every encode ends here (`encode_stream` aside): tests and fuzzing with debug assertions
    // meet any delta the grammar refuses (layers nested twice) where it is written.
    debug_assert!(
        crate::layers::check_delta(&delta, true).is_ok(),
        "an encoder wrote a delta the layer grammar refuses"
    );
    if !options.check {
        return delta;
    }
    let mut out = Vec::with_capacity(delta.len() + 1 + CHECK_LEN);
    out.push(CHECK_BYTE);
    out.extend_from_slice(&delta);
    out.extend_from_slice(&of(new).to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The check value is XXH64's low 32 bits, whole or given in pieces of any sizes.
    #[test]
    fn check_values_are_xxh64_given_in_any_pieces() {
        // From the xxHash reference implementation's sanity checks (low 32 bits).
        assert_eq!(of(b""), 0x51D8_E999);
        assert_eq!(of(b"a"), 0xA98C_6E5B);
        assert_eq!(of(b"abc"), 0xAD77_0999);
        let mut x = 0x2545_f491_u32;
        let data: Vec<u8> = (0..70_000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x.to_le_bytes()[0]
            })
            .collect();
        for len in (0..300).chain([1000, 4095, 4096, 65_537, 70_000]) {
            let whole = of(&data[..len]);
            #[cfg(feature = "zstd")]
            assert_eq!(u64::from(whole), ndelta_zstd::xxh64(&data[..len], 0) & 0xffff_ffff, "{len}");
            for piece in [1, 3, 31, 32, 33, 1000] {
                let mut h = Hasher::default();
                for chunk in data[..len].chunks(piece) {
                    h.update(chunk);
                }
                assert_eq!(h.finish(), whole, "{len} in pieces of {piece}");
            }
        }
    }

    /// A checked delta's parts; a cut one and one checked twice are refused.
    #[test]
    fn checked_deltas_split() {
        assert_eq!(split(&[2, 1]), Ok((&[2, 1][..], None)));
        assert_eq!(split(&[CHECK_BYTE, 2, 1, 4, 3, 2, 1]), Ok((&[2, 1][..], Some(0x0102_0304))));
        assert_eq!(split(&[CHECK_BYTE, 1, 2, 3]), Err(Error::Truncated));
        assert_eq!(split(&[CHECK_BYTE, CHECK_BYTE, 1, 2, 3, 4]), Err(Error::Corrupt));
    }
}
