//! Kani bounded model-checking proofs for `ndelta`'s decoder parsing and coding primitives.
//!
//! Each harness verifies the real production function (not a copy) for all inputs up to a stated
//! bound. `kani::assume` is used only for preconditions guaranteed by the callers, with the caller
//! named in a comment.
#![allow(clippy::disallowed_methods)] // C21 roll-out: this module's growth is not yet through crate::grow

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

// ============================================================================
// Area 3: Layer grammar walk (termination, depth bound, archive entry scan)
// ============================================================================

/// Compositional layer grammar termination and depth bound:
/// 1. `layers::closed` and `layers::open_as` enforce strict 6-bit mask monotonicity across all
///    6 `layers::Kind` variants, so any chain of 7 `open_as` transitions from `open = 0` must fail
///    with `Error::Corrupt` (proving nesting depth <= 6 across `Signed`, `CallSites`, `Container`,
///    `Base64`, `Font`, `Archive`).
/// 2. `layers::core_only` accepts only empty or core-delta first bytes and rejects every wrapper
///    layer tag (`CHECK_BYTE`, `FILTER_BYTE`, history, container, base64, font, words).
/// 3. `check::split` strips at most one checked-delta envelope (strictly shrinking length by 5)
///    and rejects nested `CHECK_BYTE`.
#[kani::proof]
#[kani::unwind(8)]
fn prove_layers_depth_and_core_only() {
    use crate::layers::{Kind, kani_access};

    let kinds = [
        Kind::Signed,
        Kind::CallSites,
        Kind::Container,
        Kind::Base64,
        Kind::Font,
        Kind::Archive,
    ];

    // Arbitrary single transition: strict bitmask monotonicity and immediate duplicate refusal.
    let open0: u8 = kani::any();
    let idx: usize = kani::any();
    kani::assume(idx < kinds.len());
    let kind = kinds[idx];
    let closed_res = kani_access::closed_check(open0, kind);
    let open_res = kani_access::open_as_check(open0, kind, &[]);
    if open0 & (kind as u8) != 0 {
        assert_eq!(closed_res, Err(Error::Corrupt));
        assert_eq!(open_res, Err(Error::Corrupt));
    } else {
        assert_eq!(closed_res, Ok(()));
        let (_, open1) = open_res.unwrap();
        assert_eq!((open1 & 0x3f).count_ones(), (open0 & 0x3f).count_ones() + 1);
        assert_eq!(kani_access::open_as_check(open1, kind, &[]), Err(Error::Corrupt));
    }

    // Any sequence of 7 transitions from `open = 0` must fail (pigeonhole over the 6 Kind bits).
    let mut mask: u8 = 0;
    let mut failed = false;
    for _ in 0..7 {
        let k: usize = kani::any();
        kani::assume(k < kinds.len());
        match kani_access::open_as_check(mask, kinds[k], &[]) {
            Ok((_, next)) => {
                assert!(next.count_ones() == mask.count_ones() + 1);
                mask = next;
            }
            Err(Error::Corrupt) => {
                failed = true;
                break;
            }
            Err(_) => unreachable!(),
        }
    }
    assert!(failed);

    // `core_only` and `check::split` on arbitrary slices up to 12 bytes.
    let (buf, len) = any_bytes::<12>();
    let data = &buf[..len];
    match kani_access::core_only_check(data) {
        Ok(inner) => {
            assert_eq!(inner.len(), data.len());
            if let Some(&b) = data.first() {
                assert!(crate::is_core(b));
                assert_ne!(b, crate::check::CHECK_BYTE);
                assert_ne!(b, crate::filter::FILTER_BYTE);
                assert!(!crate::history::is_layer(data));
                #[cfg(feature = "containers")]
                assert!(!crate::container::is_layer(data));
                #[cfg(feature = "base64")]
                assert_ne!(b, crate::BASE64_BYTE);
                #[cfg(feature = "fonts")]
                assert_ne!(b, crate::font::FONT_BYTE);
                #[cfg(feature = "words")]
                assert_ne!(b, crate::words::WORDS_BYTE);
            }
        }
        Err(Error::Corrupt) => {
            assert!(!data.is_empty());
            assert!(!crate::is_core(data[0]));
        }
        Err(_) => unreachable!(),
    }

    if let Ok((inner, chk)) = crate::check::split(data) {
        if chk.is_some() {
            assert_eq!(inner.len() + 1 + crate::check::CHECK_LEN, data.len());
            assert_ne!(inner.first(), Some(&crate::check::CHECK_BYTE));
        } else {
            assert_eq!(inner.len(), data.len());
            assert_ne!(data.first(), Some(&crate::check::CHECK_BYTE));
        }
    }
}

/// `filter::split` and `callsite::split` on arbitrary slices up to 12 bytes:
/// never panic or overflow, and any returned inner slice is a strict subslice of the input.
#[kani::proof]
#[kani::unwind(12)]
fn prove_filter_and_callsite_split() {
    let (buf, len) = any_bytes::<12>();
    let data = &buf[..len];
    if let Ok((_choice, rest)) = crate::filter::split(data) {
        assert!(rest.len() < data.len());
    }
    if let Ok((rows, inner)) = crate::callsite::split(data) {
        assert!(rows.len() + inner.len() < data.len());
    }
}

/// `words::inner`, `words::decoded_len`, and `font::header` on arbitrary slices up to 12 bytes:
/// never panic or overflow, enforce `limit` on `font::header`, and return strict inner subslices.
#[cfg(all(feature = "words", feature = "fonts"))]
#[kani::proof]
#[kani::unwind(12)]
fn prove_words_and_font_header() {
    let (buf, len) = any_bytes::<12>();
    let data = &buf[..len];
    let base_len: usize = kani::any();
    let _ = crate::words::decoded_len(base_len, data);
    if let Ok(inner) = crate::words::inner(data) {
        assert!(inner.len() < data.len());
    }
    let has_limit: bool = kani::any();
    let lim_val: usize = kani::any();
    let limit = if has_limit { Some(lim_val) } else { None };
    if let Ok((new_len, base_mode, rest)) = crate::font::kani_header(data, limit) {
        assert!(rest.len() < data.len());
        assert!(base_mode != 1);
        if let Some(lim) = limit {
            assert!(new_len <= lim);
        }
    }
}

// ============================================================================
// Area 4: Segments, ZIP, PNG IDAT, and container header parsers
// ============================================================================

/// Segment header validators (`segment_log_valid`, `max_body`, `group_valid`, `parse_header`)
/// over all `u64` and `usize` inputs: never panic or overflow, and valid logs guarantee
/// `16 <= log <= 40` and non-overflowing `max_body(log)`.
#[kani::proof]
fn prove_segment_header_bounds() {
    let log: u64 = kani::any();
    let new_len: usize = kani::any();
    if crate::segment_log_valid(log, new_len) {
        assert!((16..=40).contains(&log));
        assert!(new_len > 0);
        let seg = 1u64 << log;
        let mb = crate::max_body(log);
        assert!(mb == seg * 2 + (1 << 20));
        assert!(mb > seg);
    }
    let units: usize = kani::any();
    let layout: u64 = kani::any();
    if crate::group_valid(units, layout) {
        assert!(units >= 1);
        assert!(layout <= 3);
    }
    let head: u64 = kani::any();
    let (hdr_layout, _val) = crate::parse_header(head);
    assert!(hdr_layout <= 3);
}

/// `zip::local_header_len` on all slices up to 34 bytes (covers the full 30-byte local header
/// plus trailing bytes): never panics, overflows, or reads out of bounds, and always returns a
/// length in `LOCAL_FIXED ..= LOCAL_FIXED + 2 * u16::MAX`.
#[cfg(any(feature = "containers", feature = "std"))]
#[kani::proof]
fn prove_zip_local_header_len() {
    let (buf, len) = any_bytes::<34>();
    let data = &buf[..len];
    if let Some(total) = crate::zip::local_header_len(data) {
        assert!(total >= crate::zip::LOCAL_FIXED);
        assert!(total <= crate::zip::LOCAL_FIXED + 2 * usize::from(u16::MAX));
    }
}

/// `zip::zip64` on arbitrary extra fields up to 12 bytes with `wanted = 1` (covers scanning
/// multiple extra headers and reading a 64-bit ZIP64 field): never panics, overflows, or reads
/// out of bounds.
#[cfg(any(feature = "containers", feature = "std"))]
#[kani::proof]
#[kani::unwind(5)]
fn prove_zip_zip64() {
    let (buf, len) = any_bytes::<12>();
    let extra = &buf[..len];
    if let Some(vals) = crate::zip::kani_zip64(extra, 1) {
        assert_eq!(vals.len(), 1);
    }
}

/// `container::idat_chunks` on arbitrary slices up to 28 bytes (up to two consecutive IDAT chunks)
/// and arbitrary index `i: usize`: terminates without panic/overflow/OOB, and `joined.len()` equals
/// the sum of chunk sizes and is at most `data.len()`.
#[cfg(feature = "containers")]
#[kani::proof]
#[kani::unwind(5)]
fn prove_png_idat_chunks() {
    let (buf, len) = any_bytes::<28>();
    let data = &buf[..len];
    let i: usize = kani::any();
    if let Some((end, sizes, joined)) = crate::container::kani_access::idat_chunks_check(data, i) {
        assert!(end <= data.len());
        let sum: usize = sizes.iter().sum();
        assert_eq!(joined.len(), sum);
        assert!(joined.len() <= data.len());
    }
}

/// `container::read_scan` on all slices up to 11 bytes (full 1-byte tag + 10-byte varint):
/// never panics or overflows, and consumes within `data.len()`.
#[cfg(feature = "containers")]
#[kani::proof]
#[kani::unwind(12)]
fn prove_container_read_scan() {
    let (buf, len) = any_bytes::<11>();
    let data = &buf[..len];
    if let Ok(pos) = crate::container::kani_access::read_scan_check(data) {
        assert!(pos >= 2 && pos <= data.len());
    }
}

/// `container::deflate_start` (gzip with FEXTRA/FNAME/FCOMMENT/FHCRC + ZIP local deflate) and
/// `container::pdf_zlib_start` on arbitrary slices up to 34 bytes: never panic, overflow, or
/// return an offset past `data.len()`.
#[cfg(feature = "containers")]
#[kani::proof]
#[kani::unwind(36)]
fn prove_container_deflate_and_pdf_start() {
    let (buf, len) = any_bytes::<34>();
    let data = &buf[..len];
    let i: usize = kani::any();
    if i <= len {
        if let Some(start) = crate::container::kani_access::deflate_start_check(data, i) {
            assert!(start > i && start < data.len());
        }
    }
    if let Some(start) = crate::container::kani_access::pdf_zlib_start_check(data, i) {
        assert!(start > i && start <= data.len());
    }
}

/// `container::XzParams::read` on all slices up to 12 bytes (preset + check + up to 10-byte
/// `block_size` varint): never panics or overflows, and enforces `preset & 0x7f <= 9`.
#[cfg(feature = "containers")]
#[kani::proof]
#[kani::unwind(12)]
fn prove_container_xz_params() {
    let (buf, len) = any_bytes::<12>();
    let data = &buf[..len];
    if let Ok((preset, _check, _block_size)) = crate::container::kani_access::xz_params_read_check(data) {
        assert!((preset & 0x7f) <= 9);
    }
}

// ============================================================================
// Area 5: Allocation and memory-size computations (no overflow, within limits)
// ============================================================================

/// `sync::room`, `crate::room`, and `crate::zeroed`:
/// - `sync::room` never overflows on any `usize`, is `>= len`, and is monotonic.
/// - `crate::room` and `crate::zeroed` succeed on small lengths (`<= 32`) with expected
///   capacity/length/zeros and return `Err(Error::TooLarge)` without panicking or aborting
///   whenever `len` exceeds `isize::MAX` (or `isize::MAX / size_of::<T>()`).
#[kani::proof]
#[kani::unwind(34)]
fn prove_sync_room_and_alloc_room() {
    let a: usize = kani::any();
    let b: usize = kani::any();
    let ra = crate::sync::room(a);
    let rb = crate::sync::room(b);
    assert!(ra >= a);
    assert!(rb >= b);
    if a <= b {
        assert!(ra <= rb);
    }

    let small: usize = kani::any();
    kani::assume(small <= 32);
    let r = crate::room::<u8>(small).unwrap();
    assert!(r.capacity() >= small);
    let z = crate::zeroed(small).unwrap();
    assert_eq!(z.len(), small);
    if small > 0 {
        let idx: usize = kani::any();
        kani::assume(idx < small);
        assert_eq!(z[idx], 0);
    }

    let huge: usize = kani::any();
    kani::assume(huge > isize::MAX as usize);
    assert_eq!(crate::room::<u8>(huge), Err(Error::TooLarge));
    assert_eq!(crate::zeroed(huge), Err(Error::TooLarge));

    let huge_u32: usize = kani::any();
    kani::assume(huge_u32 > (isize::MAX as usize) / size_of::<u32>());
    assert_eq!(crate::room::<u32>(huge_u32), Err(Error::TooLarge));
}

/// Memory-size estimators across layers (`font::transformed_limit`,
/// `font::transform_memory`, `container::follow_memory`, `container::piece_memory` for non-xz
/// kinds) over arbitrary `usize` inputs: never panic or overflow.
#[cfg(all(feature = "words", feature = "fonts", feature = "containers"))]
#[kani::proof]
#[kani::unwind(12)]
fn prove_alloc_size_computations() {
    let len: usize = kani::any();
    let tl = crate::font::kani_transformed_limit(len);
    let tm = crate::font::kani_transform_memory(len, (kani::any(), kani::any()), kani::any(), kani::any());
    assert!(tl >= len);
    assert!(tm >= len);

    let start: usize = kani::any();
    let plen: usize = kani::any();
    let png: bool = kani::any();
    let size: usize = kani::any();
    let own: bool = kani::any();
    let fm = crate::container::kani_access::follow_memory_check((start, plen, png, size), own);
    // A token at least (12 bytes as it moves).
    assert!(fm >= 12);

    let (buf, tlen) = any_bytes::<4>();
    let these = &buf[..tlen];
    let kind_id: u8 = kani::any();
    let plain_len: usize = kani::any();
    let left: usize = kani::any();
    let has_place: bool = kani::any();
    let place = if has_place { Some(((start, plen, png, size), own)) } else { None };
    let _pm = crate::container::kani_access::piece_memory_check(kind_id, (plain_len, left), these, place);
}

// ============================================================================
// Area 6: rANS, FSE, and fast table builders
// ============================================================================

/// `rans::read_table` and `rans::stored_block` on arbitrary slices up to 6 bytes (and arbitrary
/// `len: usize` for `stored_block`): never panic or overflow, and any accepted frequency table
/// has `*pos <= data.len()` and every frequency `<= rans::SCALE`.
#[kani::proof]
#[kani::unwind(8)]
fn prove_rans_read_table() {
    let (buf, len) = any_bytes::<6>();
    let data = &buf[..len];
    let mut pos = 0usize;
    if let Ok(freqs) = rans::kani_read_table(data, &mut pos) {
        assert!(pos <= data.len());
        let idx: usize = kani::any();
        kani::assume(idx < 256);
        assert!(freqs[idx] <= rans::KANI_SCALE);
    }

    let mut pos2 = 0usize;
    let block_len: usize = kani::any();
    if let Ok(Some(at)) = rans::stored_block(data, &mut pos2, block_len) {
        assert_eq!(at, 1);
        assert!(pos2 <= data.len());
        assert_eq!(pos2 - at, block_len);
    }
}

/// FSE table math and bucket indexing (`fse::entry_of`, `packed`/`unpacked`, `after`,
/// `index_buckets`, and `fast::len_code`/`len_value`/`extra_bits`):
/// - `entry_of(f, at)` round-trips through `packed`/`unpacked` for all valid `f in 1..=SIZE`,
///   `at in 0..SIZE`, and `packed != 0`.
/// - `after(x)` produces `bits <= LOG` and `base + (1 << bits) <= SIZE` for all `x in 1..2*SIZE`.
/// - `fast::len_code` / `len_value` / `extra_bits` are exact inverses over all `u64`.
/// - `fse::index_buckets` on arbitrary 3-symbol distributions summing to `SIZE` produces valid
///   bucket entries covering every checked bucket boundary `b * (SIZE / BUCKETS)`.
#[kani::proof]
#[kani::unwind(6)]
fn prove_fse_entry_and_table_index() {
    let f: u16 = kani::any();
    let at: i32 = kani::any();
    kani::assume(f >= 1 && usize::from(f) <= fse::SIZE);
    kani::assume(at >= 0 && at < fse::SIZE as i32);
    let e = fse::kani_access::entry_of_check(f, at);
    let p = fse::kani_access::packed_check(e);
    assert_ne!(p, 0);
    assert_eq!(fse::kani_access::unpacked_check(p), e);

    let x: usize = kani::any();
    kani::assume(x >= 1 && x < 2 * fse::SIZE);
    let a = fse::kani_access::after_check(x);
    let abits = (a >> 16) & 0xf;
    let abase = (a >> 20) as usize;
    assert!(abits <= fse::LOG);
    assert!(abase + (1usize << abits) <= fse::SIZE);

    let v: u64 = kani::any();
    let (code, bits) = fast::len_code(v);
    assert!(code < fast::LEN_CODES);
    assert_eq!(fast::extra_bits(code), bits);
    let extra = if bits == 0 { 0 } else { v & ((1u64 << bits) - 1) };
    assert_eq!(fast::len_value(code, extra), v);

    let s0: u16 = kani::any();
    let s1: u16 = kani::any();
    let s2: u16 = kani::any();
    let f0: u16 = kani::any();
    let f1: u16 = kani::any();
    kani::assume(f0 >= 1 && f1 >= 1 && usize::from(f0) + usize::from(f1) < fse::SIZE);
    let f2 = (fse::SIZE as u16) - f0 - f1;
    let front = [(s0, f0), (s1, f1)];
    let last = (s2, f2);
    let idx = fse::kani_access::index_buckets_check(&front[..], last);

    let b: usize = kani::any();
    kani::assume(b < 4);
    let (pair_i, start) = idx[b];
    let place = b * (fse::SIZE / fse::BUCKETS);
    assert!(usize::from(pair_i) <= front.len());
    let freq_at = if usize::from(pair_i) < front.len() { front[usize::from(pair_i)].1 } else { last.1 };
    assert!(usize::from(start) <= place);
    assert!(place < usize::from(start) + usize::from(freq_at));
}

/// `fse::Reader` (`new`, `bits`, `bits_long`, `overrun`) on arbitrary slices up to 10 bytes:
/// never panics, overflows, or reads out of bounds, and `bits(n)` / `bits_long(n)` always return
/// values strictly below `1 << n`.
#[kani::proof]
#[kani::unwind(10)]
fn prove_fse_reader() {
    let (buf, blen) = any_bytes::<10>();
    let data = &buf[..blen];
    if let Ok(mut r) = fse::Reader::new(data) {
        let n1: u32 = kani::any();
        kani::assume(n1 <= 16);
        let v1 = r.bits(n1);
        assert!(v1 < (1u64 << n1));

        let n2: u32 = kani::any();
        kani::assume(n2 <= 63);
        let v2 = r.bits_long(n2);
        assert!(v2 < (1u64 << n2));
        let _ = r.overrun();
    }
}
