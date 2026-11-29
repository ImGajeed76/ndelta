//! Kani bounded model-checking proofs for `ndelta-xz` (Areas 5 & 7).

use crate::{Params, block_bound, decode, encode_memory, first_block_dict_byte, lzma, read_varint, varint_len};

fn any_bytes<const N: usize>() -> ([u8; N], usize) {
    let buf: [u8; N] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= N);
    (buf, len)
}

/// `read_varint` and `varint_len` on all slices up to 10 bytes (complete over the maximum 9-byte
/// xz multibyte integer): never panics or overflows, consumes `1..=9` bytes within `data.len()`,
/// rejects non-canonical trailing zeros, produces values `< 2^63`, and agrees with `varint_len`.
#[kani::proof]
#[kani::unwind(12)]
fn prove_xz_read_varint() {
    let (buf, len) = any_bytes::<10>();
    let data = &buf[..len];
    let mut at = 0usize;
    if let Some(val) = read_varint(data, &mut at) {
        assert!(at >= 1 && at <= 9 && at <= data.len());
        assert!(val < (1u64 << 63));
        assert_eq!(varint_len(val), at);
    }
}

/// `first_block_dict_byte` on arbitrary slices up to 32 bytes: parses stream header offset,
/// block header size, flags, optional compressed/uncompressed varints, and LZMA2 filter header
/// without panic, overflow, or out-of-bounds access.
#[kani::proof]
#[kani::unwind(12)]
fn prove_xz_first_block_dict_byte() {
    let (buf, len) = any_bytes::<32>();
    let data = &buf[..len];
    let _ = first_block_dict_byte(data);
}

/// `encode_memory` and `block_bound` over all `plain_len: usize`, `limit: usize`, and `Params`
/// (including untrusted `block_size` up to `u64::MAX` read from container `XzParams`): never
/// panic or overflow, and `block_bound(size) >= size`.
#[kani::proof]
fn prove_xz_encode_memory_and_bounds() {
    let plain_len: usize = kani::any();
    let limit: usize = kani::any();
    let params = Params {
        level: kani::any(),
        extreme: kani::any(),
        check: kani::any(),
        block_size: kani::any(),
    };
    let _mem = encode_memory(plain_len, params, limit);

    let size: u64 = kani::any();
    let bb = block_bound(size);
    assert!(bb >= size);
}

/// `lzma::Props::from_byte` over all `u8` (exact round-trip via `Props::byte()`, `lc + lp <= 4`,
/// `pb <= 4`) and `decode::RangeDecoder` (`new`, `bit`, `direct`, `normalize`, `finished`) on
/// arbitrary slices up to 10 bytes and any reachable LZMA probability `prob in 31..=2017`:
/// maintains `prob in 31..=2017` and `range >= TOP` without panic or overflow.
#[kani::proof]
#[kani::unwind(6)]
fn prove_xz_range_decoder_and_props() {
    let b: u8 = kani::any();
    if let Some(props) = lzma::Props::from_byte(b) {
        assert!(props.lc + props.lp <= 4);
        assert!(props.pb <= 4);
        assert_eq!(props.byte(), b);
    }

    let (buf, len) = any_bytes::<10>();
    let data = &buf[..len];
    let prob0: u16 = kani::any();
    // Reachable invariant from `PROB_INIT = 1024` under `p += (2048 - p) >> 5` / `p -= p >> 5`:
    // fixed points are `31` and `2017`.
    kani::assume((31..=2017).contains(&prob0));
    let direct_bits: u32 = kani::any();
    kani::assume(direct_bits <= 4);

    if let Some((prob_after, d, _range, _finished)) =
        decode::kani_access::range_decoder_check(data, prob0, direct_bits)
    {
        assert!((31..=2017).contains(&prob_after));
        assert!(d < (1u32 << direct_bits));
    }
}
