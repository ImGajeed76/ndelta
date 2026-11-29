//! Kani bounded model-checking proofs for `ndelta`'s decoder parsing and coding primitives.
//!
//! Each harness verifies the real production function (not a copy) for all inputs up to a stated
//! bound. `kani::assume` is used only for preconditions guaranteed by the callers, with the caller
//! named in a comment.

use crate::prelude::*;
use crate::{BitReader, Error, SPLICE_REMOVED_K, fast, fse, rans, raw, rc, read_varint, splice_header, write_varint};

/// Helper: symbolic slice of length `0..=MAX` backed by a stack array.
fn any_bytes<const MAX: usize>() -> ([u8; MAX], usize) {
    let buf: [u8; MAX] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= MAX);
    (buf, len)
}

// ---------------------------------------------------------------------------
// Area 1: Varint / length readers, exp-Golomb, and splice header reader
// ---------------------------------------------------------------------------

/// `read_varint` on all slices up to 12 bytes (covers the 10-byte u64 max plus trailing bytes):
/// never panics or overflows, consumes `1..=min(10, len)` bytes on `Ok`, and round-trips
/// canonically via `write_varint`.
#[kani::proof]
#[kani::unwind(13)]
fn prove_read_varint() {
    let (buf, len) = any_bytes::<12>();
    let data = &buf[..len];
    match read_varint(data) {
        Ok((value, used)) => {
            assert!(used >= 1 && used <= 10 && used <= len);
            let mut reencoded = Vec::with_capacity(12);
            write_varint(&mut reencoded, value);
            assert_eq!(reencoded.as_slice(), &data[..used]);
        }
        Err(Error::Truncated) => {
            assert!(len < 10);
        }
        Err(Error::Corrupt) => {}
        Err(_) => unreachable!("read_varint only returns Truncated or Corrupt"),
    }
}

/// `raw::varint` and `raw::varint_hot` agree identically with `read_varint` on all inputs up to
/// 11 bytes (including non-minimal, truncated, and >10-byte inputs).
#[kani::proof]
#[kani::unwind(12)]
fn prove_raw_varint_agreement() {
    let (buf, len) = any_bytes::<11>();
    let data = &buf[..len];

    let mut pos1 = 0usize;
    let r1 = raw::kani_varint(data, &mut pos1);

    let mut pos2 = 0usize;
    let r2 = raw::kani_varint_hot(data, &mut pos2);

    let r0 = read_varint(data);

    match r0 {
        Ok((v, used)) => {
            assert_eq!(r1, Ok(v));
            assert_eq!(pos1, used);
            assert_eq!(r2, Ok(v));
            assert_eq!(pos2, used);
        }
        Err(e) => {
            assert_eq!(r1, Err(e));
            assert_eq!(r2, Err(e));
        }
    }
}

/// `rans::read_varint` on all slices up to 6 bytes (covers 5-byte u32 max plus trailing byte):
/// never panics or overflows, advances `pos` within `data.len()`, and round-trips canonically.
#[kani::proof]
#[kani::unwind(7)]
fn prove_rans_read_varint() {
    let (buf, len) = any_bytes::<6>();
    let data = &buf[..len];
    let mut pos = 0usize;
    match rans::kani_read_varint(data, &mut pos) {
        Ok(value) => {
            assert!(pos >= 1 && pos <= 5 && pos <= len);
            let mut reencoded = Vec::with_capacity(6);
            rans::kani_write_varint(&mut reencoded, value);
            assert_eq!(reencoded.as_slice(), &data[..pos]);
        }
        Err(Error::Truncated | Error::Corrupt) => {
            assert!(pos <= len);
        }
        Err(_) => unreachable!("rans::read_varint only returns Truncated or Corrupt"),
    }
}

/// `BitReader::exp_golomb` with `k = SPLICE_REMOVED_K` (2) on arbitrary slices up to 2 bytes
/// (16 bits): terminates, never panics or overflows, and reads within `data.len()`.
#[kani::proof]
#[kani::unwind(18)]
fn prove_bitreader_exp_golomb() {
    let (buf, len) = any_bytes::<2>();
    let data = &buf[..len];
    let start_bit: usize = kani::any();
    kani::assume(start_bit < 8);
    let mut br = BitReader { data, at: start_bit };
    match br.exp_golomb(SPLICE_REMOVED_K) {
        Ok(_val) => {
            assert!(br.bytes() <= len);
            assert!(br.at <= len * 8);
        }
        Err(Error::Truncated | Error::Corrupt) => {}
        Err(_) => unreachable!("exp_golomb only returns Truncated or Corrupt"),
    }
}

/// `splice_header(base_len, delta)` on arbitrary `delta` up to 2 bytes (16 bits) and any
/// `base_len <= 15`: never panics, overflows, or reads out of bounds, and every `Ok` result
/// satisfies `prefix + removed <= base_len` and `hdr_bytes <= delta.len()`.
#[kani::proof]
#[kani::unwind(18)]
fn prove_splice_header() {
    let base_len: usize = kani::any();
    // Bounded for CBMC unwind tractability (`position_bits(base_len) <= 4`): all 4 splice kinds,
    // prefix/removed/inserted combinations, and padding checks are exercised within 16 bits.
    kani::assume(base_len <= 15);
    let (buf, len) = any_bytes::<2>();
    let delta = &buf[..len];
    match splice_header(base_len, delta) {
        Ok((prefix, removed, hdr_bytes, _inserted)) => {
            assert!(hdr_bytes >= 1 && hdr_bytes <= len);
            assert!(prefix.checked_add(removed).is_some_and(|end| end <= base_len));
        }
        Err(Error::Truncated | Error::Corrupt) => {}
        Err(_) => unreachable!("splice_header only returns Truncated or Corrupt"),
    }
}

/// `fast::read_number` on an `fse::Reader` built from arbitrary bytes up to 10 bytes: never
/// panics or overflows.
#[kani::proof]
#[kani::unwind(12)]
fn prove_fast_read_number() {
    let (buf, len) = any_bytes::<10>();
    let data = &buf[..len];
    if let Ok(mut r) = fse::Reader::new(data) {
        let _ = fast::read_number(&mut r);
    }
}

/// `fast::read_gamma` on an `fse::Reader` built from arbitrary bytes up to 8 bytes: never panics
/// or overflows, and always returns `>= 1` on `Ok`.
#[kani::proof]
#[kani::unwind(34)]
fn prove_fast_read_gamma() {
    let (buf, len) = any_bytes::<8>();
    let data = &buf[..len];
    if let Ok(mut r) = fse::Reader::new(data) {
        if let Ok(g) = fast::read_gamma(&mut r) {
            assert!(g >= 1);
        }
    }
}

// ---------------------------------------------------------------------------
// Area 2: Range coder renormalisation, probability updates, and exact-end check
// ---------------------------------------------------------------------------

/// `rc::update`, `rc::fine_update`, and `rc::fine_update_zero` preserve probability bounds and
/// never panic or overflow for all valid probabilities and update counts.
#[kani::proof]
#[kani::unwind(2)]
fn prove_rc_prob_update_bounds() {
    // Coarse probability: `get(prob)` in `1..PROB_ONE`, `count` in `0..=MAX_COUNT`.
    let p: u16 = kani::any();
    let count: u16 = kani::any();
    kani::assume(p >= 1 && u32::from(p) < rc::kani_access::PROB_ONE);
    kani::assume(u32::from(count) <= rc::kani_access::MAX_COUNT);
    let mut prob = rc::make_prob(p, count);
    assert_eq!(rc::get(prob), u32::from(p));
    let bit: bool = kani::any();
    rc::update(&mut prob, bit);
    let p_after = rc::get(prob);
    assert!(p_after >= 1 && p_after < rc::kani_access::PROB_ONE);

    // Fine probability: any `low <= FINE_MASK` and `count <= FINE_LIMIT`.
    let fine_low: u32 = kani::any();
    let fine_count: u32 = kani::any();
    kani::assume(fine_low <= rc::kani_access::FINE_MASK);
    kani::assume(fine_count <= rc::kani_access::FINE_LIMIT);
    let fine: rc::FineProb = (fine_count << rc::kani_access::FINE_BITS) | fine_low;
    let fg = rc::kani_access::fine_get(fine);
    assert!(fg >= 1 && fg <= 0xffff);

    if kani::any() {
        let mut f1 = fine;
        rc::kani_access::fine_update(&mut f1, bit);
        assert!((f1 >> rc::kani_access::FINE_BITS) <= rc::kani_access::FINE_LIMIT);
        let fg1 = rc::kani_access::fine_get(f1);
        assert!(fg1 >= 1 && fg1 <= 0xffff);
    } else {
        let mut fz = fine;
        rc::kani_access::fine_update_zero(&mut fz);
        assert!((fz >> rc::kani_access::FINE_BITS) <= rc::kani_access::FINE_LIMIT);
        let fgz = rc::kani_access::fine_get(fz);
        assert!(fgz >= 1 && fgz <= 0xffff);
    }
}

/// Range decoder renormalisation across `bit`, `fine_bit`, `fine_bit_rare`, `bit_at`, and
/// `static_bit` on arbitrary untrusted bytes (including `0xff..ff` where `code >= range`):
/// maintains `range >= TOP` without panic, overflow, or underflow.
#[kani::proof]
#[kani::unwind(6)]
fn prove_rc_renorm_bits() {
    let (buf, len) = any_bytes::<10>();
    let data = &buf[..len];
    let mut dec = rc::Decoder::new(data);
    let (_, range0, _) = dec.kani_state();
    assert!(range0 >= rc::kani_access::TOP);

    let mut prob: rc::Prob = 0; // initial 1/2
    let mut fine: rc::FineProb = 0; // initial 1/2

    for _ in 0..2 {
        let op: u8 = kani::any();
        match op % 5 {
            0 => {
                let _ = dec.bit(&mut prob);
            }
            1 => {
                let _ = dec.fine_bit(&mut fine);
            }
            2 => {
                let _ = dec.fine_bit_rare(&mut fine);
            }
            3 => {
                let p: u32 = kani::any();
                // Guaranteed by callers (`model.rs`, `cm.rs`): `p in 1..PROB_ONE`.
                kani::assume(p >= 1 && p < rc::kani_access::PROB_ONE);
                let _ = dec.bit_at(p);
            }
            _ => {
                let zero: u32 = kani::any();
                // Guaranteed by callers (`fast_approx.rs` probs): fixed 16-bit prob in `1..=65535`.
                kani::assume(zero >= 1 && zero <= 0xffff);
                let _ = dec.static_bit(zero);
            }
        }
        let (_, range, _) = dec.kani_state();
        assert!(range >= rc::kani_access::TOP);
    }
}

/// Range decoder `direct` for `count <= 2` (the comparison fast path) on arbitrary untrusted
/// `code: u32` and `range >= TOP`: maintains `range >= TOP` and returns `< 2^count` without
/// overflow or underflow.
#[kani::proof]
#[kani::unwind(5)]
fn prove_rc_renorm_direct_small() {
    let (buf, len) = any_bytes::<6>();
    let data = &buf[..len];
    let range: u32 = kani::any();
    let code: u32 = kani::any();
    kani::assume(range >= rc::kani_access::TOP);
    let mut dec = rc::Decoder::kani_from_parts(data, 0, range, code);

    let count: u32 = kani::any();
    kani::assume(count <= 2);
    let v = dec.direct(count);
    assert!(v < (1u64 << count));
    let (_, range_after, _) = dec.kani_state();
    assert!(range_after >= rc::kani_access::TOP);
}

/// `rc::Decoder::ended()` never panics or overflows on any decoder state (including untrusted
/// streams with `code >= range`), and whenever it returns `true`, `pos - data.len() <= PADDING`
/// and `!overrun()`.
#[kani::proof]
#[kani::unwind(6)]
fn prove_rc_ended() {
    let (buf, len) = any_bytes::<12>();
    let data = &buf[..len];
    let pos: usize = kani::any();
    let range: u32 = kani::any();
    let code: u32 = kani::any();
    kani::assume(range >= rc::kani_access::TOP);
    let dec = rc::Decoder::kani_from_parts(data, pos, range, code);
    let ended = dec.ended();
    if ended {
        assert!(pos >= len && pos - len <= rc::kani_access::PADDING);
        assert!(!dec.overrun());
    }
}
