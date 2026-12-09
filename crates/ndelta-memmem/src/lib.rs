//! Substring search for ndelta.
//!
//! A needle's two rarest bytes (by how common each byte is in text, programs, fonts and
//! images) are compared at 32 positions at once; only positions where both match are compared
//! in full. On x86-64 the compares use AVX2 where the processor has it and SSE2 otherwise;
//! elsewhere plain Rust (which compilers do not vectorize well here).

#![no_std]
// Growth the input decides goes through this crate's fallible helpers, or says what bounds it (C22,
// `clippy.toml`): the plain forms refused here.
#![cfg_attr(not(test), deny(clippy::disallowed_methods))]
#![deny(unsafe_code)]

#[cfg(any(feature = "std", test))]
extern crate std;

/// Positions compared per step, one mask bit each.
const LANES: usize = 32;

/// The first position of `needle` in `haystack` (0 for an empty needle).
#[must_use]
pub fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    match needle {
        [] => Some(0),
        _ if needle.len() > haystack.len() => None,
        &[byte] => find_byte(haystack, byte),
        _ => dispatch!(find_pair(haystack, needle)),
    }
}

/// The first position of `byte` in `haystack`.
#[must_use]
pub fn find_byte(haystack: &[u8], byte: u8) -> Option<usize> {
    dispatch!(find_byte(haystack, byte))
}

/// Whether the processor has AVX2 (and the OS saves its registers), detected at run time: by
/// `std` where there is one, else by `cpuid` and `xgetbv` once, cached.
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
#[inline(always)]
fn has_avx2() -> bool {
    #[cfg(feature = "std")]
    {
        std::is_x86_feature_detected!("avx2")
    }
    #[cfg(not(feature = "std"))]
    {
        use core::sync::atomic::{AtomicU8, Ordering};
        // 0: not yet known, 1: no, 2: yes.
        static KNOWN: AtomicU8 = AtomicU8::new(0);
        match KNOWN.load(Ordering::Relaxed) {
            0 => {
                let yes = detect_avx2();
                KNOWN.store(if yes { 2 } else { 1 }, Ordering::Relaxed);
                yes
            }
            known => known == 2,
        }
    }
}

/// Whether CPUID leaf 0/1/7 and XCR0 report AVX2 with OS-saved YMM state, checking
/// `max_leaf >= 7` before touching leaf 7.
#[cfg(any(all(target_arch = "x86_64", target_feature = "sse2", not(feature = "std"), not(miri)), test))]
fn avx2_from_cpuid(
    max_leaf: u32,
    basic_ecx: impl FnOnce() -> u32,
    xcr0: impl FnOnce() -> u64,
    ext_ebx: impl FnOnce() -> u32,
) -> bool {
    if max_leaf < 7 {
        return false;
    }
    let ecx = basic_ecx();
    if ecx & (1 << 27) == 0 || ecx & (1 << 28) == 0 {
        return false;
    }
    xcr0() & 6 == 6 && ext_ebx() & (1 << 5) != 0
}

/// AVX2 by `cpuid` (leaf 0 max leaf >= 7, leaf 7 EBX bit 5), with AVX and OS-saved YMM state
/// (leaf 1 ECX bits 27 and 28, `xgetbv` bits 1 and 2).
#[cfg(all(target_arch = "x86_64", target_feature = "sse2", not(feature = "std"), not(miri)))]
fn detect_avx2() -> bool {
    use core::arch::x86_64::{__cpuid, __cpuid_count, _xgetbv};
    avx2_from_cpuid(
        __cpuid(0).eax,
        || __cpuid(1).ecx,
        || {
            #[allow(unsafe_code)]
            // SAFETY: OSXSAVE (leaf 1 ECX bit 27, checked before invoking this) means `xgetbv` is available.
            unsafe {
                _xgetbv(0)
            }
        },
        || __cpuid_count(7, 0).ebx,
    )
}

/// Under Miri, which cannot run `cpuid` and `xgetbv` (inline assembly): whether the build enables
/// AVX2 (`-C target-feature=+avx2`), as `std`'s detection answers there, so that both versions are
/// checked.
#[cfg(all(target_arch = "x86_64", target_feature = "sse2", not(feature = "std"), miri))]
fn detect_avx2() -> bool {
    cfg!(target_feature = "avx2")
}

/// Calls the version of a search for this processor.
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
macro_rules! dispatch {
    ($search:ident($($arg:expr),*)) => {
        if crate::has_avx2() {
            #[allow(unsafe_code)]
            // SAFETY: the processor has AVX2 (detected above).
            unsafe {
                avx2::$search($($arg),*)
            }
        } else {
            #[allow(unsafe_code)]
            // SAFETY: built only where the target enables SSE2 (every x86-64 OS target does).
            unsafe {
                sse2::$search($($arg),*)
            }
        }
    };
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
macro_rules! dispatch {
    ($search:ident($($arg:expr),*)) => {{
        #[allow(unsafe_code)]
        // SAFETY: built only where the target enables NEON (every AArch64 OS target does).
        unsafe {
            neon::$search($($arg),*)
        }
    }};
}

#[cfg(not(any(all(target_arch = "x86_64", target_feature = "sse2"), all(target_arch = "aarch64", target_feature = "neon"))))]
macro_rules! dispatch {
    ($search:ident($($arg:expr),*)) => {
        plain::$search($($arg),*)
    };
}
use dispatch;

/// The searches, built on `equal` (bit `k` set where `chunk[k] == byte`) and compiled with
/// the target features given.
macro_rules! searches {
    ($(#[$feature:meta])*) => {
        /// See [`crate::find_byte`].
        $(#[$feature])*
        pub(crate) fn find_byte(haystack: &[u8], byte: u8) -> Option<usize> {
            let mut at = 0;
            while let Some(chunk) = haystack.get(at..).and_then(<[u8]>::first_chunk::<LANES>) {
                let mask = equal(chunk, byte);
                if mask != 0 {
                    return Some(at + mask.trailing_zeros() as usize);
                }
                at += LANES;
            }
            // The rest as one more step ending at the end, without the positions seen.
            if let Some(chunk) = haystack.last_chunk::<LANES>()
                && at < haystack.len()
            {
                let seen = at + LANES - haystack.len();
                let mask = equal(chunk, byte) >> seen;
                return (mask != 0).then(|| at + mask.trailing_zeros() as usize);
            }
            haystack[at..].iter().position(|&b| b == byte).map(|p| at + p)
        }

        /// [`crate::find`] for needles of at least two bytes, no longer than `haystack`.
        $(#[$feature])*
        pub(crate) fn find_pair(haystack: &[u8], needle: &[u8]) -> Option<usize> {
            let (first, second) = rarest(needle);
            let (rare, other) = (needle[first], needle[second]);
            // The last position a match can start at.
            let last = haystack.len() - needle.len();
            let pair = |at: usize| {
                let rares = haystack[at + first..].first_chunk::<LANES>();
                let others = haystack[at + second..].first_chunk::<LANES>();
                rares.map_or(0, |c| equal(c, rare)) & others.map_or(0, |c| equal(c, other))
            };
            let verify = |at: usize, mut mask: u32| {
                while mask != 0 {
                    let start = at + mask.trailing_zeros() as usize;
                    if haystack[start..start + needle.len()] == *needle {
                        return Some(start);
                    }
                    mask &= mask - 1;
                }
                None
            };
            let mut at = 0;
            while at + LANES <= last + 1 {
                if let Some(found) = verify(at, pair(at)) {
                    return Some(found);
                }
                at += LANES;
            }
            if at > last {
                return None;
            }
            // The rest as one more step ending at the last start, without the positions seen.
            if last + 1 >= LANES {
                let end = last + 1 - LANES;
                return verify(at, pair(end) >> (at - end));
            }
            (at..=last).find(|&start| {
                haystack[start + first] == rare
                    && haystack[start + second] == other
                    && haystack[start..start + needle.len()] == *needle
            })
        }
    };
}

/// Plain Rust.
#[cfg_attr(any(all(target_arch = "x86_64", target_feature = "sse2"), all(target_arch = "aarch64", target_feature = "neon")), allow(dead_code))]
mod plain {
    use super::{LANES, rarest};

    searches!();

    #[inline(always)]
    fn equal(chunk: &[u8; LANES], byte: u8) -> u32 {
        let mut mask = 0;
        for (k, &b) in chunk.iter().enumerate() {
            mask |= u32::from(b == byte) << k;
        }
        mask
    }
}

/// SSE2: two 16-byte compares per step.
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
mod sse2 {
    use super::{LANES, rarest};
    use core::arch::x86_64::{__m128i, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi8};

    searches!(#[target_feature(enable = "sse2")]);

    #[inline]
    #[target_feature(enable = "sse2")]
    fn equal(chunk: &[u8; LANES], byte: u8) -> u32 {
        let byte = _mm_set1_epi8(byte.cast_signed());
        let (low, high) = chunk.split_at(16);
        let half = |half: &[u8]| {
            #[allow(unsafe_code, clippy::cast_ptr_alignment)]
            // SAFETY: `half` holds 16 bytes; the load has no alignment requirement.
            let bytes = unsafe { _mm_loadu_si128(half.as_ptr().cast::<__m128i>()) };
            _mm_movemask_epi8(_mm_cmpeq_epi8(bytes, byte)).cast_unsigned()
        };
        half(low) | half(high) << 16
    }
}

/// NEON (AArch64): two 16-byte compares per step; the bit mask comes from summing each half's
/// matching lanes weighted 1, 2, 4, … 128 (NEON has no move-mask instruction).
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
mod neon {
    use super::{LANES, rarest};
    use core::arch::aarch64::{vaddv_u8, vandq_u8, vceqq_u8, vdupq_n_u8, vget_high_u8, vget_low_u8, vld1q_u8};

    searches!(#[target_feature(enable = "neon")]);

    /// Lane weights for the bit mask.
    const WEIGHTS: [u8; 16] = [1, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128];

    #[inline]
    #[target_feature(enable = "neon")]
    fn equal(chunk: &[u8; LANES], byte: u8) -> u32 {
        let byte = vdupq_n_u8(byte);
        #[allow(unsafe_code)]
        // SAFETY: `WEIGHTS` holds 16 bytes.
        let weights = unsafe { vld1q_u8(WEIGHTS.as_ptr()) };
        let (low, high) = chunk.split_at(16);
        let half = |half: &[u8]| {
            #[allow(unsafe_code)]
            // SAFETY: `half` holds 16 bytes; the load has no alignment requirement.
            let bytes = unsafe { vld1q_u8(half.as_ptr()) };
            let bits = vandq_u8(vceqq_u8(bytes, byte), weights);
            u32::from(vaddv_u8(vget_low_u8(bits))) | u32::from(vaddv_u8(vget_high_u8(bits))) << 8
        };
        half(low) | half(high) << 16
    }
}

/// AVX2: one 32-byte compare per step.
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
mod avx2 {
    use super::{LANES, rarest};
    use core::arch::x86_64::{__m256i, _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_movemask_epi8, _mm256_set1_epi8};

    searches!(#[target_feature(enable = "avx2")]);

    #[inline]
    #[target_feature(enable = "avx2")]
    fn equal(chunk: &[u8; LANES], byte: u8) -> u32 {
        #[allow(unsafe_code, clippy::cast_ptr_alignment)]
        // SAFETY: `chunk` holds 32 bytes; the load has no alignment requirement.
        let bytes = unsafe { _mm256_loadu_si256(chunk.as_ptr().cast::<__m256i>()) };
        _mm256_movemask_epi8(_mm256_cmpeq_epi8(bytes, _mm256_set1_epi8(byte.cast_signed()))).cast_unsigned()
    }
}

/// Positions of the two least common bytes of `needle` (at least two bytes long) by
/// [`RANK`]: few places of a haystack have both (fair3 text keys: 16–22 times fewer than its
/// first and last byte).
#[inline(always)]
fn rarest(needle: &[u8]) -> (usize, usize) {
    let rank = |i: usize| RANK[usize::from(needle[i])];
    let (mut first, mut second) = if rank(1) < rank(0) { (1, 0) } else { (0, 1) };
    for i in 2..needle.len() {
        if rank(i) < rank(first) {
            second = first;
            first = i;
        } else if rank(i) < rank(second) {
            second = i;
        }
    }
    (first, second)
}

/// How common each byte is, as its place in the order of byte frequencies (0: the rarest),
/// measured on ndelta's tuning corpora: fair3 text (weighted twice), bigcorpus executables,
/// everyday2 fonts and images, at most 8 MB per file.
const RANK: [u8; 256] = [
    254, 240, 221, 207, 203, 210, 205, 199, 198, 209, 233, 169, 172, 179, 156, 218,
    186, 161, 155, 144, 178, 193, 181, 149, 152, 109, 108, 122, 112, 140, 147, 162,
    255, 110, 237, 166, 187, 136, 174, 159, 185, 171, 113, 117, 250, 238, 251, 215,
    253, 243, 242, 230, 235, 229, 234, 223, 227, 222, 212, 141, 128, 168, 154, 116,
    170, 201, 145, 190, 191, 200, 126, 119, 228, 196, 75, 94, 204, 165, 175, 142,
    173, 52, 151, 182, 184, 148, 160, 95, 100, 58, 106, 157, 133, 176, 65, 219,
    130, 248, 208, 239, 231, 252, 217, 214, 220, 247, 137, 183, 236, 224, 244, 246,
    226, 93, 245, 241, 249, 225, 206, 197, 195, 202, 118, 129, 102, 150, 54, 47,
    164, 153, 135, 188, 158, 194, 91, 60, 87, 213, 27, 211, 83, 189, 55, 64,
    104, 46, 25, 14, 49, 42, 19, 21, 48, 17, 8, 1, 44, 20, 4, 10,
    66, 15, 7, 0, 9, 2, 6, 5, 53, 12, 26, 11, 16, 13, 3, 22,
    138, 28, 77, 38, 67, 121, 84, 62, 139, 50, 96, 85, 79, 120, 143, 86,
    163, 92, 70, 123, 89, 29, 81, 107, 97, 80, 43, 36, 180, 24, 39, 31,
    216, 192, 73, 51, 32, 33, 37, 30, 88, 35, 41, 57, 23, 18, 34, 76,
    103, 45, 90, 40, 59, 74, 56, 69, 167, 132, 68, 99, 105, 63, 61, 78,
    115, 71, 82, 111, 101, 72, 125, 134, 146, 98, 124, 131, 114, 127, 177, 232,
];

#[cfg(test)]
mod tests {
    use std::vec::Vec;
    use std::vec;
    /// A search: the needle's first position in the haystack.
    type Find = fn(&[u8], &[u8]) -> Option<usize>;

    /// `find` with the given single-byte and pair searches.
    fn with(
        haystack: &[u8],
        needle: &[u8],
        byte: impl Fn(&[u8], u8) -> Option<usize>,
        pair: impl Fn(&[u8], &[u8]) -> Option<usize>,
    ) -> Option<usize> {
        match needle {
            [] => Some(0),
            _ if needle.len() > haystack.len() => None,
            &[b] => byte(haystack, b),
            _ => pair(haystack, needle),
        }
    }

    /// Every version this processor runs, by name.
    #[allow(unsafe_code)]
    fn versions() -> Vec<(&'static str, Find)> {
        // Only the plain versions elsewhere (32-bit x86 among them).
        #[cfg_attr(not(any(target_arch = "x86_64", target_arch = "aarch64")), allow(unused_mut))]
        let mut all: Vec<(&'static str, Find)> = vec![
            ("dispatched", super::find),
            ("plain", |h, n| with(h, n, super::plain::find_byte, super::plain::find_pair)),
        ];
        #[cfg(target_arch = "aarch64")]
        {
            // SAFETY: NEON is part of every AArch64 processor.
            all.push(("neon", |h, n| with(h, n, |h, b| unsafe { super::neon::find_byte(h, b) }, |h, n| unsafe { super::neon::find_pair(h, n) })));
        }
        #[cfg(target_arch = "x86_64")]
        {
            // SAFETY: SSE2 is part of every x86-64 processor.
            all.push(("sse2", |h, n| with(h, n, |h, b| unsafe { super::sse2::find_byte(h, b) }, |h, n| unsafe { super::sse2::find_pair(h, n) })));
            if std::is_x86_feature_detected!("avx2") {
                // SAFETY: only where the processor has AVX2.
                all.push(("avx2", |h, n| with(h, n, |h, b| unsafe { super::avx2::find_byte(h, b) }, |h, n| unsafe { super::avx2::find_pair(h, n) })));
            }
        }
        all
    }

    /// A small generator for test data (xorshift).
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            usize::try_from(self.next() % n as u64).unwrap_or(0)
        }
    }

    #[test]
    fn same_as_memchr() {
        let versions = versions();
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        // Miri runs a hundredth (each version still meets every alphabet and length class).
        for round in 0..if cfg!(miri) { 300 } else { 30_000 } {
            let alphabet = [2, 3, 4, 16, 256][round % 5];
            let len = rng.below(if round % 7 == 0 { 600 } else { 90 });
            #[allow(clippy::cast_possible_truncation)]
            let haystack: Vec<u8> = (0..len).map(|_| (rng.below(alphabet) as u8).wrapping_add(b'a')).collect();
            let n = rng.below(if round % 11 == 0 { 70 } else { 12 });
            let needle: Vec<u8> = if len > n && rng.below(2) == 0 {
                let at = rng.below(len - n + 1);
                haystack[at..at + n].to_vec()
            } else {
                #[allow(clippy::cast_possible_truncation)]
                (0..n).map(|_| (rng.below(alphabet) as u8).wrapping_add(b'a')).collect()
            };
            let expected = memchr::memmem::find(&haystack, &needle);
            for (name, find) in &versions {
                assert_eq!(find(&haystack, &needle), expected, "{name}: {haystack:?} {needle:?}");
            }
        }
    }

    #[test]
    fn edges() {
        for (name, find) in versions() {
            assert_eq!(find(b"", b""), Some(0), "{name}");
            assert_eq!(find(b"", b"a"), None, "{name}");
            assert_eq!(find(b"a", b"ab"), None, "{name}");
            let mut long = vec![b'x'; 1000];
            long[999] = b'y';
            assert_eq!(find(&long, b"xy"), Some(998), "{name}");
            assert_eq!(find(&long, b"y"), Some(999), "{name}");
            assert_eq!(find(&long, &long), Some(0), "{name}");
            assert_eq!(find(&long[..999], b"y"), None, "{name}");
            long[40] = 0;
            assert_eq!(find(&long, &[b'x', 0, b'x']), Some(39), "{name}");
            // Every length around the step size, the match at every place.
            for len in 1..100 {
                for at in 0..len {
                    let mut hay = vec![b'a'; len];
                    hay[at] = b'b';
                    assert_eq!(find(&hay, b"b"), Some(at), "{name} {len} {at}");
                    if at + 1 < len {
                        hay[at + 1] = b'c';
                        assert_eq!(find(&hay, b"bc"), Some(at), "{name} {len} {at}");
                    }
                }
            }
        }
    }

    #[test]
    fn cpuid_max_leaf_guarded() {
        let osxsave_avx = (1 << 27) | (1 << 28);
        let avx2 = 1 << 5;
        for max_leaf in [0, 1, 6] {
            assert!(!super::avx2_from_cpuid(
                max_leaf,
                || panic!("leaf 1 queried when max_leaf={max_leaf} < 7"),
                || panic!("xgetbv called when max_leaf={max_leaf} < 7"),
                || panic!("leaf 7 queried when max_leaf={max_leaf} < 7"),
            ));
        }
        assert!(!super::avx2_from_cpuid(
            7,
            || 1 << 28,
            || panic!("xgetbv called without OSXSAVE"),
            || panic!("leaf 7 queried without OSXSAVE"),
        ));
        assert!(!super::avx2_from_cpuid(
            7,
            || osxsave_avx,
            || 2,
            || panic!("leaf 7 queried when YMM state not OS-saved"),
        ));
        assert!(!super::avx2_from_cpuid(7, || osxsave_avx, || 6, || 0));
        assert!(super::avx2_from_cpuid(7, || osxsave_avx, || 6, || avx2));
    }
}
