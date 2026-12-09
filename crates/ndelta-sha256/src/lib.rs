//! SHA-256 (FIPS 180-4) for ndelta: the check of xz streams, and the page hashes of code
//! signatures that a delta's decoder recomputes. With the processor's SHA instructions where it
//! has them (x86-64 SHA-NI, `AArch64` SHA2: about 1.5-2 cycles a byte against 12), detected at run
//! time (`std` on `AArch64` targets that do not have them by default); else plain Rust.

#![no_std]
// Growth the input decides goes through this crate's fallible helpers, or says what bounds it (C22,
// `clippy.toml`): the plain forms refused here.
#![cfg_attr(not(test), deny(clippy::disallowed_methods))]
#![deny(unsafe_code)]

#[cfg(feature = "std")]
extern crate std;

/// SHA-256 round constants.
const K: [u32; 64] = [
    0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1, 0x923f_82a4, 0xab1c_5ed5,
    0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3, 0x72be_5d74, 0x80de_b1fe, 0x9bdc_06a7, 0xc19b_f174,
    0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f, 0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da,
    0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7, 0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967,
    0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc, 0x5338_0d13, 0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85,
    0xa2bf_e8a1, 0xa81a_664b, 0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070,
    0x19a4_c116, 0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
    0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208, 0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7, 0xc671_78f2,
];

/// The initial state.
const H0: [u32; 8] = [
    0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a, 0x510e_527f, 0x9b05_688c, 0x1f83_d9ab, 0x5be0_cd19,
];

/// The SHA-256 digest of `data`.
#[must_use]
pub fn sha256(data: &[u8]) -> [u8; 32] {
    digest(data, compress)
}

/// [`sha256`] with the blocks compressed by `compress`.
fn digest(data: &[u8], compress: fn(&mut [u32; 8], &[[u8; 64]])) -> [u8; 32] {
    let mut h = H0;
    let (blocks, rest) = data.as_chunks::<64>();
    compress(&mut h, blocks);
    // The rest, a one bit, zeros, and the length in bits.
    let mut tail = [0u8; 128];
    tail[..rest.len()].copy_from_slice(rest);
    tail[rest.len()] = 0x80;
    let blocks = if rest.len() < 56 { 1 } else { 2 };
    let bits = (data.len() as u64).wrapping_mul(8);
    tail[blocks * 64 - 8..blocks * 64].copy_from_slice(&bits.to_be_bytes());
    compress(&mut h, &tail.as_chunks::<64>().0[..blocks]);
    let mut out = [0u8; 32];
    for (o, x) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        *o = x.to_be_bytes();
    }
    out
}

/// Compresses `blocks` into `h` with the processor's SHA instructions if it has them.
fn compress(h: &mut [u32; 8], blocks: &[[u8; 64]]) {
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    if has_sha_ni() {
        #[allow(unsafe_code)]
        // SAFETY: the processor has SHA-NI, SSSE3 and SSE4.1 (detected above).
        unsafe {
            x86::compress(h, blocks);
        }
        return;
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if has_sha2() {
        #[allow(unsafe_code)]
        // SAFETY: the processor has the SHA2 instructions (detected above).
        unsafe {
            arm::compress(h, blocks);
        }
        return;
    }
    portable(h, blocks);
}

/// Whether CPUID leaf 0/1/7 reports SHA-NI, SSSE3 and SSE4.1 (checking `max_leaf >= 7` before
/// touching leaf 7, since older x86 CPUs return the highest supported leaf's data for unsupported
/// leaves).
#[cfg(any(all(target_arch = "x86_64", target_feature = "sse2", not(miri)), test))]
fn sha_ni_from_cpuid(
    max_leaf: u32,
    basic_ecx: impl FnOnce() -> u32,
    ext_ebx: impl FnOnce() -> u32,
) -> bool {
    if max_leaf < 7 {
        return false;
    }
    let ecx = basic_ecx();
    ecx & (1 << 9) != 0 && ecx & (1 << 19) != 0 && ext_ebx() & (1 << 29) != 0
}

/// Whether the processor has SHA-NI, SSSE3 and SSE4.1 (`cpuid` leaf 0 max leaf >= 7, leaf 1 ECX
/// bits 9 and 19, leaf 7 EBX bit 29), detected once.
#[cfg(all(target_arch = "x86_64", target_feature = "sse2", not(miri)))]
fn has_sha_ni() -> bool {
    use core::sync::atomic::{AtomicU8, Ordering};
    // 0: not yet known, 1: no, 2: yes.
    static KNOWN: AtomicU8 = AtomicU8::new(0);
    match KNOWN.load(Ordering::Relaxed) {
        0 => {
            use core::arch::x86_64::{__cpuid, __cpuid_count};
            let yes = sha_ni_from_cpuid(
                __cpuid(0).eax,
                || __cpuid(1).ecx,
                || __cpuid_count(7, 0).ebx,
            );
            KNOWN.store(if yes { 2 } else { 1 }, Ordering::Relaxed);
            yes
        }
        known => known == 2,
    }
}

/// Under Miri, which cannot run `cpuid` (inline assembly): whether the build enables the three
/// features (`-C target-feature=+sha,+ssse3,+sse4.1`), so that the instructions' version is checked
/// there too, and the plain one without them.
#[cfg(all(target_arch = "x86_64", target_feature = "sse2", miri))]
fn has_sha_ni() -> bool {
    cfg!(all(target_feature = "sha", target_feature = "ssse3", target_feature = "sse4.1"))
}

/// Whether the processor has the SHA2 instructions: every target that has them by default
/// (Apple's), else detected by `std`.
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
fn has_sha2() -> bool {
    #[cfg(target_feature = "sha2")]
    return true;
    #[cfg(all(not(target_feature = "sha2"), feature = "std"))]
    return std::arch::is_aarch64_feature_detected!("sha2");
    #[allow(unreachable_code)]
    false
}

/// [`compress`] in plain Rust.
#[allow(clippy::many_single_char_names)]
fn portable(h: &mut [u32; 8], blocks: &[[u8; 64]]) {
    for chunk in blocks {
        let mut w = [0u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
}

/// SHA-NI: two rounds an instruction on the state as (A, B, E, F) and (C, D, G, H).
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
mod x86 {
    use core::arch::x86_64::{
        __m128i, _mm_add_epi32, _mm_alignr_epi8, _mm_extract_epi32, _mm_set_epi32, _mm_sha256msg1_epu32,
        _mm_sha256msg2_epu32, _mm_sha256rnds2_epu32, _mm_shuffle_epi32,
    };

    /// Four words as lanes 0 to 3.
    #[allow(clippy::cast_possible_wrap)]
    #[target_feature(enable = "sse2")]
    fn lanes(w: [u32; 4]) -> __m128i {
        _mm_set_epi32(w[3] as i32, w[2] as i32, w[1] as i32, w[0] as i32)
    }

    #[allow(clippy::cast_sign_loss, clippy::many_single_char_names)]
    #[target_feature(enable = "sha,sse2,ssse3,sse4.1")]
    pub(crate) fn compress(h: &mut [u32; 8], blocks: &[[u8; 64]]) {
        let [a, b, c, d, e, f, g, hh] = *h;
        let (mut abef, mut cdgh) = (lanes([f, e, b, a]), lanes([hh, g, d, c]));
        let k: [__m128i; 16] = core::array::from_fn(|i| lanes([super::K[4 * i], super::K[4 * i + 1], super::K[4 * i + 2], super::K[4 * i + 3]]));
        for block in blocks {
            let (abef0, cdgh0) = (abef, cdgh);
            let mut w: [__m128i; 4] = core::array::from_fn(|i| {
                let word = |j: usize| u32::from_be_bytes(*block[16 * i + 4 * j..].first_chunk().unwrap_or(&[0; 4]));
                lanes([word(0), word(1), word(2), word(3)])
            });
            for (i, k) in k.iter().enumerate() {
                if i >= 4 {
                    let next = _mm_sha256msg1_epu32(w[i % 4], w[(i + 1) % 4]);
                    let next = _mm_add_epi32(next, _mm_alignr_epi8::<4>(w[(i + 3) % 4], w[(i + 2) % 4]));
                    w[i % 4] = _mm_sha256msg2_epu32(next, w[(i + 3) % 4]);
                }
                let t = _mm_add_epi32(w[i % 4], *k);
                cdgh = _mm_sha256rnds2_epu32(cdgh, abef, t);
                abef = _mm_sha256rnds2_epu32(abef, cdgh, _mm_shuffle_epi32::<0x0e>(t));
            }
            abef = _mm_add_epi32(abef, abef0);
            cdgh = _mm_add_epi32(cdgh, cdgh0);
        }
        let lane = |v: __m128i, i: usize| -> u32 {
            (match i {
                0 => _mm_extract_epi32::<0>(v),
                1 => _mm_extract_epi32::<1>(v),
                2 => _mm_extract_epi32::<2>(v),
                _ => _mm_extract_epi32::<3>(v),
            }) as u32
        };
        *h = [lane(abef, 3), lane(abef, 2), lane(cdgh, 3), lane(cdgh, 2), lane(abef, 1), lane(abef, 0), lane(cdgh, 1), lane(cdgh, 0)];
    }
}

/// `AArch64` SHA2: four rounds an instruction pair on the state as (A, B, C, D) and (E, F, G, H).
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
mod arm {
    use core::arch::aarch64::{
        uint32x4_t, vaddq_u32, vdupq_n_u32, vgetq_lane_u32, vsetq_lane_u32, vsha256h2q_u32, vsha256hq_u32,
        vsha256su0q_u32, vsha256su1q_u32,
    };

    #[target_feature(enable = "neon")]
    fn lanes(w: [u32; 4]) -> uint32x4_t {
        let v = vdupq_n_u32(w[0]);
        let v = vsetq_lane_u32::<1>(w[1], v);
        let v = vsetq_lane_u32::<2>(w[2], v);
        vsetq_lane_u32::<3>(w[3], v)
    }

    #[target_feature(enable = "neon,sha2")]
    pub(crate) fn compress(h: &mut [u32; 8], blocks: &[[u8; 64]]) {
        let (mut abcd, mut efgh) = (lanes([h[0], h[1], h[2], h[3]]), lanes([h[4], h[5], h[6], h[7]]));
        let k: [uint32x4_t; 16] = core::array::from_fn(|i| lanes([super::K[4 * i], super::K[4 * i + 1], super::K[4 * i + 2], super::K[4 * i + 3]]));
        for block in blocks {
            let (abcd0, efgh0) = (abcd, efgh);
            let mut w: [uint32x4_t; 4] = core::array::from_fn(|i| {
                let word = |j: usize| u32::from_be_bytes(*block[16 * i + 4 * j..].first_chunk().unwrap_or(&[0; 4]));
                lanes([word(0), word(1), word(2), word(3)])
            });
            for (i, k) in k.iter().enumerate() {
                if i >= 4 {
                    w[i % 4] = vsha256su1q_u32(vsha256su0q_u32(w[i % 4], w[(i + 1) % 4]), w[(i + 2) % 4], w[(i + 3) % 4]);
                }
                let t = vaddq_u32(w[i % 4], *k);
                let before = abcd;
                abcd = vsha256hq_u32(abcd, efgh, t);
                efgh = vsha256h2q_u32(efgh, before, t);
            }
            abcd = vaddq_u32(abcd, abcd0);
            efgh = vaddq_u32(efgh, efgh0);
        }
        *h = [
            vgetq_lane_u32::<0>(abcd),
            vgetq_lane_u32::<1>(abcd),
            vgetq_lane_u32::<2>(abcd),
            vgetq_lane_u32::<3>(abcd),
            vgetq_lane_u32::<0>(efgh),
            vgetq_lane_u32::<1>(efgh),
            vgetq_lane_u32::<2>(efgh),
            vgetq_lane_u32::<3>(efgh),
        ];
    }
}

#[cfg(test)]
#[allow(clippy::cast_possible_truncation)]
mod tests {
    extern crate alloc;
    use alloc::string::String;

    #[test]
    fn known_values() {
        let hex = |d: [u8; 32]| {
            use core::fmt::Write;
            d.iter().fold(String::new(), |mut s, b| {
                let _ = write!(s, "{b:02x}");
                s
            })
        };
        assert_eq!(hex(super::sha256(b"")), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(hex(super::sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(
            hex(super::sha256(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // Tails of 55 to 64 bytes take one or two final blocks.
        let long = [0x61u8; 1000];
        assert_eq!(hex(super::sha256(&long[..55])), "9f4390f8d30c2dd92ec9f095b65e2b9ae9b0a925a5258e241c9f1e910f734318");
        assert_eq!(hex(super::sha256(&long[..56])), "b35439a4ac6f0948b6d6f9e3c6af0f5f590ce20f1bde7090ef7970686ec6738a");
        assert_eq!(hex(super::sha256(&long[..64])), "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb");
    }

    /// The processor's instructions (where it has them) and plain Rust agree at every length
    /// around the block and padding edges.
    #[test]
    fn instructions_as_plain() {
        let data: alloc::vec::Vec<u8> = (0..5000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 11) as u8).collect();
        for len in (0..300).chain([4095, 4096, 4097, 5000]) {
            assert_eq!(super::sha256(&data[..len]), super::digest(&data[..len], super::portable), "{len}");
        }
    }

    #[test]
    fn cpuid_max_leaf_guarded() {
        let ssse3_sse41 = (1 << 9) | (1 << 19);
        let sha_ni = 1 << 29;
        for max_leaf in [0, 1, 6] {
            assert!(!super::sha_ni_from_cpuid(
                max_leaf,
                || panic!("leaf 1 queried when max_leaf={max_leaf} < 7"),
                || panic!("leaf 7 queried when max_leaf={max_leaf} < 7"),
            ));
        }
        assert!(super::sha_ni_from_cpuid(7, || ssse3_sse41, || sha_ni));
        assert!(!super::sha_ni_from_cpuid(7, || 1 << 9, || panic!("leaf 7 queried without SSE4.1")));
        assert!(!super::sha_ni_from_cpuid(7, || 1 << 19, || panic!("leaf 7 queried without SSSE3")));
        assert!(!super::sha_ni_from_cpuid(7, || ssse3_sse41, || 0));
    }
}
