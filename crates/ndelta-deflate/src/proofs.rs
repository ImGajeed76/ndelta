//! Kani bounded model-checking proofs for `ndelta-deflate` inflate parsers and tables (Area 7).

use crate::Error;
use crate::inflate::{self, kani_access};
use crate::trees;

fn any_bytes<const N: usize>() -> ([u8; N], usize) {
    let buf: [u8; N] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= N);
    (buf, len)
}

/// `Bits` (`refill`, `refill_slow`, `take`, `used`, `overrun`) on arbitrary slices up to 16 bytes
/// (covering both the 8-byte fast refill path and the slow tail path) and any two reads
/// `n1, n2 <= 32`: never panics or overflows, returns values `< 2^n`, tracks `used == n1 + n2`,
/// and flags `overrun` iff `n1 + n2 > data.len() * 8`.
#[kani::proof]
#[kani::unwind(10)]
fn prove_deflate_bits_refill_and_take() {
    let (buf, len) = any_bytes::<16>();
    let data = &buf[..len];
    let n1: u32 = kani::any();
    let n2: u32 = kani::any();
    kani::assume(n1 <= 32 && n2 <= 32);
    let (v1, v2, used, overrun) = kani_access::bits_check(data, n1, n2);
    if n1 < 32 {
        assert!(v1 < (1u32 << n1));
    }
    if n2 < 32 {
        assert!(v2 < (1u32 << n2));
    }
    assert_eq!(used, (n1 + n2) as usize);
    assert_eq!(overrun, used > len * 8);
}

/// RFC 1951 length/distance code tables (`trees::LENGTH_CODE`, `BASE_LENGTH`, `EXTRA_LBITS`,
/// `dist_code`, `BASE_DIST`, `EXTRA_DBITS`, `trees::reverse`) and `inflate::pack` over all
/// valid match lengths (`3..=258`), distances (`1..=32768`), and code widths (`1..=15`):
/// exact round-trip without panic or out-of-bounds access.
#[kani::proof]
fn prove_deflate_codes_and_pack() {
    let len: usize = kani::any();
    kani::assume((3..=258).contains(&len));
    let lc = usize::from(trees::LENGTH_CODE[len - 3]);
    assert!(lc < 29);
    let base_l = usize::from(trees::BASE_LENGTH[lc]) + 3;
    let extra_l = u32::from(trees::EXTRA_LBITS[lc]);
    assert!(len >= base_l);
    assert!(len - base_l < (1usize << extra_l));

    let dist: usize = kani::any();
    kani::assume((1..=32768).contains(&dist));
    let dc = trees::dist_code(dist - 1);
    assert!(dc < 30);
    let base_d = usize::from(trees::BASE_DIST[dc]) + 1;
    let extra_d = u32::from(trees::EXTRA_DBITS[dc]);
    assert!(dist >= base_d);
    assert!(dist - base_d < (1usize << extra_d));

    let width: usize = kani::any();
    kani::assume((1..=15).contains(&width));
    let code: u16 = kani::any();
    kani::assume(code < (1u16 << width));
    let rev = trees::reverse(code, width);
    assert!(rev < (1u16 << width));
    assert_eq!(trees::reverse(rev, width), code);

    let b: u8 = kani::any();
    let pl = inflate::pack(inflate::Token::Literal(b));
    assert_eq!(pl & (inflate::COPY | inflate::STORED), 0);
    assert_eq!(pl, u32::from(b));

    let pc = inflate::pack(inflate::Token::Copy { len: len as u16, dist: dist as u16 });
    assert_ne!(pc & inflate::COPY, 0);
    assert_eq!(((pc >> 16) & 0x3fff) as usize, len);
    assert_eq!((pc & 0xffff) as usize, dist);
}

/// `Table::decode_long_here` (canonical decoding for codes longer than `FAST_BITS = 10`, lengths
/// `11..=15`) over all `buf: u64` and arbitrary canonical `(first, index, count)` tables whose
/// symbol indices fit within `symbols[..288]`: never panics, overflows, or indexes out of bounds,
/// and returns a code length strictly in `11..=15` or `Err(Error::Corrupt)`.
#[kani::proof]
#[kani::unwind(10)]
fn prove_deflate_decode_long() {
    let first: [u32; 16] = kani::any();
    let index: [u16; 16] = kani::any();
    let count: [u16; 16] = kani::any();
    for len in 11..16 {
        // Guaranteed by `Table::build`: `index[len] + count[len] <= total <= 288`.
        kani::assume(usize::from(index[len]) + usize::from(count[len]) <= 288);
    }
    let sym: u16 = kani::any();
    kani::assume(sym < 32);
    let empty: bool = kani::any();
    let buf: u64 = kani::any();
    match kani_access::decode_long_check(first, index, count, sym, empty, buf) {
        Ok((_entry, code_len)) => {
            assert!(!empty);
            assert!((11..=15).contains(&code_len));
        }
        Err(Error::Corrupt) => {}
        Err(_) => unreachable!(),
    }
}

/// `Inflater::stored` on arbitrary slices up to 12 bytes with arbitrary pre-consumed header bits
/// (`0..8`) and arbitrary `limit: usize`: validates `len == !nlen & 0xffff`, enforces `limit`,
/// never panics or overflows, and leaves `pos <= data.len()`.
#[kani::proof]
#[kani::unwind(10)]
fn prove_deflate_stored_block() {
    let (buf, len) = any_bytes::<12>();
    let data = &buf[..len];
    let pre_bits: u32 = kani::any();
    kani::assume(pre_bits <= 7);
    let limit: usize = kani::any();
    if let Ok((_pad, slen, end_pos)) = kani_access::stored_check(data, pre_bits, limit) {
        assert!(usize::from(slen) <= limit);
        assert!(end_pos <= data.len());
    }
}

/// `copy_back` exact equivalence with byte-by-byte LZ77 copy on bounded buffers (`pos <= 6`,
/// `1 <= dist <= pos`, `3 <= clen <= 8`), covering both non-overlapping 16-byte copies and
/// overlapping short-period `PATTERN_STEP[dist]` copies.
#[kani::proof]
#[kani::unwind(10)]
fn prove_deflate_copy_back() {
    let init: [u8; 6] = kani::any();
    let pos: usize = kani::any();
    let dist: usize = kani::any();
    let clen: usize = kani::any();
    kani::assume((1..=6).contains(&pos));
    kani::assume((1..=pos).contains(&dist));
    kani::assume((3..=8).contains(&clen));

    let mut fast_buf = [0u8; 6 + 8 + 16];
    let mut ref_buf = [0u8; 6 + 8 + 16];
    fast_buf[..pos].copy_from_slice(&init[..pos]);
    ref_buf[..pos].copy_from_slice(&init[..pos]);

    kani_access::copy_back_check(&mut fast_buf, pos, dist, clen);
    for k in 0..clen {
        ref_buf[pos + k] = ref_buf[pos - dist + k];
    }
    let idx: usize = kani::any();
    kani::assume(idx < pos + clen);
    assert_eq!(fast_buf[idx], ref_buf[idx]);
}
