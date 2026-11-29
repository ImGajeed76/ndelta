//! Kani bounded proofs for `ndelta-zstd` header parsing, memory accounting, bit readers,
//! repeat-offset transitions and LZ77 sequence copying.

use crate::bits::{Backward, Container, Forward};
use crate::block::kani_access::{
    MAX_LL, MAX_ML, MAX_OF, WILD, copy_sequence, ll_value, ml_value, of_value, repeat_offset,
};
use crate::{Error, after_size, frame_header, grow, stream_memory};

#[kani::proof]
#[kani::unwind(10)]
fn prove_zstd_frame_header() {
    let buf: [u8; 18] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= buf.len());
    let slice = &buf[..len];

    if let Ok(h) = frame_header(slice) {
        assert!(h.at >= 5);
        assert!(h.at <= len);
        if let Some(w) = h.window {
            assert!(w >= 1024);
            assert!(w <= 1 << 31);
        }
    }

    let used: usize = kani::any();
    kani::assume(used <= buf.len());
    let more: usize = kani::any();
    let limit: usize = kani::any();
    let res = grow(&buf[..used], more, limit);
    let expected = used.checked_add(more).is_some_and(|end| end <= limit);
    assert_eq!(res.is_ok(), expected);
}

#[kani::proof]
#[kani::unwind(10)]
fn prove_zstd_after_size() {
    let buf: [u8; 18] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= buf.len());
    let slice = &buf[..len];

    if let Ok(sz) = after_size(slice) {
        // after_size only accepts single-segment frames with no checksum and no dict id.
        assert_eq!(slice[4] & 0x20, 0x20);
        assert_eq!(slice[4] & 0x1F, 0);
        if slice[4] == 0x20 {
            assert!(sz < 256);
        }
    }
}

#[kani::proof]
fn prove_zstd_stream_memory_and_codes() {
    let plain_len: usize = kani::any();
    let level: i32 = kani::any();
    if let Some(mem) = stream_memory(plain_len, level) {
        if plain_len < 7 {
            assert_eq!(mem, 0);
        } else {
            assert!(mem > 0);
        }
    }

    let ll: usize = kani::any();
    kani::assume(ll <= MAX_LL);
    let (_, ll_extra) = ll_value(ll);
    assert!(ll_extra <= 16);

    let ml: usize = kani::any();
    kani::assume(ml <= MAX_ML);
    let (ml_base, ml_extra) = ml_value(ml);
    assert!(ml_base >= 3);
    assert!(ml_extra <= 16);

    let of: usize = kani::any();
    kani::assume(of <= MAX_OF);
    let (of_base, of_extra) = of_value(of);
    assert_eq!(of_base, 1u32 << of);
    assert_eq!(usize::from(of_extra), of);
}

#[kani::proof]
fn prove_zstd_repeat_offset() {
    let mut reps: [usize; 3] = kani::any();
    kani::assume(reps[0] >= 1 && reps[1] >= 1 && reps[2] >= 1);
    let offset_value: u64 = kani::any();
    kani::assume(offset_value >= 1);
    let lit_len: usize = kani::any();

    if let Ok(offset) = repeat_offset(&mut reps, offset_value, lit_len) {
        assert!(offset >= 1);
        assert_eq!(reps[0], offset);
        assert!(reps[1] >= 1);
        assert!(reps[2] >= 1);
    }
}

#[kani::proof]
fn prove_zstd_copy_sequence() {
    // Concrete prefix (16 + 1 = 17) and match length (18 > 16) ensure CBMC statically bounds
    // `while k < len` to 1-2 iterations while keeping `offset` (1..=18: all 15 overlapping
    // offsets, both non-overlapping offsets 16..=17, and OOB 18) and all buffer bytes symbolic.
    const HIST: usize = 16;
    const RUN: usize = 1;
    const LEN: usize = 18;
    let offset: usize = kani::any();
    kani::assume(offset >= 1 && offset <= HIST + RUN + 1);

    let literals: [u8; RUN + WILD] = kani::any();
    let mut out: [u8; HIST + RUN + LEN + WILD] = kani::any();
    let valid = offset <= HIST + RUN;

    let mut expected = [0u8; HIST + RUN + LEN];
    expected.copy_from_slice(&out[..HIST + RUN + LEN]);
    expected[HIST] = literals[0];
    if valid {
        let from = HIST + RUN - offset;
        for k in 0..LEN {
            expected[HIST + RUN + k] = expected[from + k];
        }
    }

    let total = HIST + RUN + LEN;
    match copy_sequence(&literals, 0, RUN, &mut out, HIST, 0, offset, LEN) {
        Ok(new_at) => {
            assert!(valid);
            assert_eq!(new_at, total);
            let probe: usize = kani::any();
            kani::assume(probe < total);
            assert_eq!(out[probe], expected[probe]);
        }
        Err(Error::Corrupt) => {
            assert!(!valid);
        }
        Err(_) => unreachable!(),
    }
}

#[kani::proof]
fn prove_zstd_bits_readers() {
    let buf: [u8; 16] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= buf.len());
    let slice = &buf[..len];

    // Forward bit reader
    let mut fwd = Forward::new(slice);
    let n1: u32 = kani::any();
    let n2: u32 = kani::any();
    kani::assume(n1 <= 32 && n2 <= 32);
    let v1 = fwd.peek(n1);
    if n1 < 32 {
        assert!(v1 < (1u32 << n1));
    }
    fwd.skip(n1);
    let v2 = fwd.peek(n2);
    if n2 < 32 {
        assert!(v2 < (1u32 << n2));
    }
    fwd.skip(n2);
    assert_eq!(fwd.bytes(), (n1 as usize + n2 as usize).div_ceil(8));

    // Container backward bit reader
    if let Ok(mut c) = Container::new(slice) {
        let a: u32 = kani::any();
        let b: u32 = kani::any();
        kani::assume(a <= 28 && b <= 28);
        let ra = c.read(a);
        let rb = c.read(b);
        assert!(ra < (1u64 << a));
        assert!(rb < (1u64 << b));
        c.refill();
        let p: u32 = kani::any();
        kani::assume(p >= 1 && p <= 11);
        let pk = c.peek(p);
        assert!(pk < (1usize << p));
        c.skip(p);
        let _ = c.finished();
    }

    // Backward bit reader
    if let Ok(mut bw) = Backward::new(slice) {
        let m1: u32 = kani::any();
        let m2: u32 = kani::any();
        kani::assume(m1 <= 56 && m2 <= 56);
        let w1 = bw.read(m1);
        let w2 = bw.read(m2);
        assert!(w1 < (1u64 << m1));
        assert!(w2 < (1u64 << m2));
        let _ = bw.overflowed();
    }
}
