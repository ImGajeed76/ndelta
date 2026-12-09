//! Suffix arrays by induced sorting (SA-IS: Nong, Zhang and Chan, "Two Efficient Algorithms
//! for Linear Time Suffix Array Construction", 2011), in safe Rust but for a prefetch hint on x86-64.
//!
//! Suffixes are classified as S (smaller than the next suffix) or L (larger); the leftmost S
//! suffixes of each run (LMS) are sorted first, by sorting the substrings between them and,
//! where those are not all different, the string of their names recursively; the order of
//! every other suffix is then induced from them in two scans.

#![no_std]
// Growth the input decides goes through this crate's fallible helpers, or says what bounds it (C22,
// `clippy.toml`): the plain forms refused here.
#![cfg_attr(not(test), deny(clippy::disallowed_methods))]
#![deny(unsafe_code)]

extern crate alloc;
#[cfg(test)]
extern crate std;

use alloc::vec;
use alloc::vec::Vec;

/// Marks an empty slot of the suffix array during construction.
const EMPTY: u32 = u32::MAX;

/// The suffix array of `text`: the start positions of its suffixes in lexicographic order
/// (a suffix that is a prefix of another comes first).
///
/// # Panics
///
/// If `text` has 2^30 bytes or more, or its array (4 bytes a byte) more than a `Vec` holds:
/// 2^29 bytes or more on 32-bit targets.
#[must_use]
#[allow(clippy::disallowed_methods)] // the suffix array: 4 bytes a byte of the input, within `isize::MAX` (asserted above)
pub fn suffix_array(text: &[u8]) -> Vec<u32> {
    // In the array's bytes: on 32-bit targets a text of 2^29 bytes passed the bound in bytes of
    // text and panicked with "capacity overflow" (council round 14, Sol L2).
    assert!(text.len() < 1 << 30 && text.len() <= isize::MAX.unsigned_abs() / 4, "text too long");
    let mut sa = vec![EMPTY; text.len()];
    sais(text, 256, &mut sa);
    sa
}

/// A symbol of a string being sorted: a byte at the top level, a name below it.
trait Symbol: Copy + Ord {
    fn index(self) -> usize;
}

impl Symbol for u8 {
    #[inline(always)]
    fn index(self) -> usize {
        usize::from(self)
    }
}

impl Symbol for u32 {
    #[inline(always)]
    fn index(self) -> usize {
        self as usize
    }
}

/// Fills `sa` (as long as `s`) with the suffix array of `s`, whose symbols are below `k`.
/// (Names as in the paper.)
#[allow(clippy::many_single_char_names)]
#[allow(clippy::disallowed_methods)] // the reduced problem: at most half the input
fn sais<T: Symbol>(s: &[T], k: usize, sa: &mut [u32]) {
    let n = s.len();
    match n {
        0 => return,
        1 => {
            sa[0] = 0;
            return;
        }
        _ => {}
    }
    let lms_at = Lms::new(s);
    let counts = counts(s, k);
    let far = n >= PREFETCH_FROM;
    let induce = if far { induce::<T, true> } else { induce::<T, false> };

    // Sort the LMS substrings: their suffixes at the ends of their buckets in text order,
    // then induce.
    sa.fill(EMPTY);
    let mut ends = tails(&counts);
    for i in lms_at.rev() {
        let b = &mut ends[s[i].index()];
        *b -= 1;
        sa[*b as usize] = to_u32(i);
    }
    induce(s, &counts, sa);

    // Gather the sorted LMS positions at the front: the suffixes the S scan induced that
    // follow an L suffix.
    let mut lms = 0;
    for i in 0..n {
        let p = sa[i];
        if p & INDUCED_S != 0 && p & PRECEDED_BY_S == 0 && p & POSITION != 0 {
            sa[lms] = p & POSITION;
            lms += 1;
        }
    }
    let (sorted, rest) = sa.split_at_mut(lms);
    rest.fill(EMPTY);
    // Each LMS substring's length (to the next LMS position, inclusive; 0 for the last,
    // which reaches the end of the text and equals no other) at `p / 2`: positions of LMS
    // suffixes are at least 2 apart, so these slots do not collide.
    let mut next = n;
    for i in lms_at.rev() {
        rest[i / 2] = if next == n { 0 } else { to_u32(next - i + 1) };
        next = i;
    }
    // Name the substrings: equal substrings get equal names, in sorted order. Equal symbols
    // over equal lengths mean equal types too.
    let mut names = 0u32;
    let mut previous = (0, 0);
    for k in 0..sorted.len() {
        if let Some(&ahead) = sorted.get(k + AHEAD).filter(|_| far) {
            prefetch(rest, ahead as usize / 2);
            prefetch(s, ahead as usize);
        }
        let p = sorted[k] as usize;
        let len = rest[p / 2] as usize;
        let (q, q_len) = previous;
        if len == 0 || len != q_len || s[p..p + len] != s[q..q + len] {
            names += 1;
        }
        previous = (p, len);
        rest[p / 2] = names - 1;
    }

    // The reduced string: the names in text order.
    let mut reduced: Vec<u32> = rest.iter().copied().filter(|&name| name != EMPTY).collect();
    let mut reduced_sa = vec![EMPTY; lms];
    if (names as usize) < lms {
        sais(&reduced, names as usize, &mut reduced_sa);
    } else {
        for (i, &name) in reduced.iter().enumerate() {
            reduced_sa[name as usize] = to_u32(i);
        }
    }

    // The LMS positions in text order (reusing `reduced`), then in sorted order.
    for (j, i) in lms_at.iter().enumerate() {
        reduced[j] = to_u32(i);
    }
    for k in 0..reduced_sa.len() {
        if let Some(&ahead) = reduced_sa.get(k + AHEAD).filter(|_| far) {
            prefetch(&reduced, ahead as usize);
        }
        reduced_sa[k] = reduced[reduced_sa[k] as usize];
    }

    // Place the sorted LMS suffixes at the ends of their buckets (keeping their order) and
    // induce the rest.
    sa.fill(EMPTY);
    let mut ends = tails(&counts);
    for &p in reduced_sa.iter().rev() {
        let b = &mut ends[s[p as usize].index()];
        *b -= 1;
        sa[*b as usize] = p;
    }
    induce(s, &counts, sa);
    for p in sa.iter_mut() {
        *p &= POSITION;
    }
}

/// Top bit of an entry during the induce scans: the suffix before it is S (not induced in
/// the L scan, induced in the S scan). With it the scans need no type lookups.
const PRECEDED_BY_S: u32 = 1 << 31;
/// Next bit: the S scan placed the entry (it is an S suffix).
const INDUCED_S: u32 = 1 << 30;
/// The position bits of an entry.
const POSITION: u32 = INDUCED_S - 1;

/// Induces L suffixes from the LMS suffixes in `sa` (left to right), then S suffixes from the
/// L suffixes (right to left). The entries keep their marks (`PRECEDED_BY_S`, `INDUCED_S`).
/// With `FAR`, symbols are fetched into the cache ahead.
#[allow(clippy::many_single_char_names)]
fn induce<T: Symbol, const FAR: bool>(s: &[T], counts: &[u32], sa: &mut [u32]) {
    let n = s.len();
    // An L suffix `j` is preceded by an S suffix exactly where `s[j - 1] < s[j]`; an S
    // suffix where `s[j - 1] <= s[j]`.
    let flag = |j: usize, s_type: bool| {
        let preceded_by_s = j > 0 && if s_type { s[j - 1] <= s[j] } else { s[j - 1] < s[j] };
        to_u32(j) | if preceded_by_s { PRECEDED_BY_S } else { 0 }
    };
    let mut heads = heads(counts);
    // The last suffix is L (the end of the text is smaller than any symbol) and the first
    // of its bucket.
    let last = &mut heads[s[n - 1].index()];
    sa[*last as usize] = flag(n - 1, false);
    *last += 1;
    // The symbols `AHEAD` entries on are fetched into the cache early (the entry may still
    // change: only a hint).
    let touch = |sa: &[u32], i: usize| {
        if let Some(&q) = sa.get(i).filter(|_| FAR) {
            prefetch(s, ((q & POSITION) as usize).wrapping_sub(1));
        }
    };
    for i in 0..n {
        touch(sa, i + AHEAD);
        let p = sa[i];
        // LMS suffixes (placed unflagged) and L suffixes preceded by L suffixes.
        if p != EMPTY && p & PRECEDED_BY_S == 0 && p > 0 {
            let j = p as usize - 1;
            let b = &mut heads[s[j].index()];
            sa[*b as usize] = flag(j, false);
            *b += 1;
        }
    }
    let mut ends = tails(counts);
    for i in (0..n).rev() {
        touch(sa, i.wrapping_sub(AHEAD));
        let p = sa[i];
        if p != EMPTY && p & PRECEDED_BY_S != 0 {
            let j = (p & POSITION) as usize - 1;
            let b = &mut ends[s[j].index()];
            *b -= 1;
            sa[*b as usize] = flag(j, true) | INDUCED_S;
        }
    }
}

/// How far ahead the induce scans fetch symbols.
const AHEAD: usize = 32;
/// Strings shorter than this are not fetched ahead: with their suffix array (under 640 KB) they
/// stay in a core's second-level cache, and the fetches were a sixth of the instructions.
const PREFETCH_FROM: usize = 1 << 17;

/// Asks the processor to fetch `s[i]` into the cache (nothing if `i` is out of bounds).
#[inline(always)]
fn prefetch<T>(s: &[T], i: usize) {
    #[cfg(all(target_arch = "x86_64", target_feature = "sse"))]
    if let Some(x) = s.get(i) {
        use core::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
        #[allow(unsafe_code)]
        // SAFETY: built only where the target enables SSE (every x86-64 OS target); a prefetch
        // reads nothing back and changes no memory.
        unsafe {
            _mm_prefetch::<_MM_HINT_T0>(core::ptr::from_ref(x).cast());
        }
    }
    #[cfg(not(all(target_arch = "x86_64", target_feature = "sse")))]
    let _ = (s, i);
}

/// The LMS positions of a string (S suffixes after an L suffix), one bit each: scans visit
/// only them, a word of bits at a time.
struct Lms(Vec<u64>);

impl Lms {
    #[allow(clippy::disallowed_methods)] // a bit a symbol of the input (its caller bounds the input: `isize::MAX / 4`)
    fn new<T: Symbol>(s: &[T]) -> Self {
        let n = s.len();
        let mut bits = vec![0u64; n.div_ceil(64)];
        // The last suffix is L; each earlier one is S if smaller than the next, or equal and
        // the next is S.
        let mut next_s = false;
        for i in (0..n - 1).rev() {
            let is_s = s[i] < s[i + 1] || (s[i] == s[i + 1] && next_s);
            if is_s {
                bits[i / 64] |= 1 << (i % 64);
            }
            next_s = is_s;
        }
        // S with an L before it; position 0 has none before it.
        let mut before = 1;
        for w in &mut bits {
            let s_bits = *w;
            *w &= !(s_bits << 1 | before);
            before = s_bits >> 63;
        }
        Self(bits)
    }

    /// The LMS positions in increasing order.
    fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().enumerate().flat_map(|(w, &bits)| {
            let mut bits = bits;
            core::iter::from_fn(move || {
                (bits != 0).then(|| {
                    let i = w * 64 + bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    i
                })
            })
        })
    }

    /// The LMS positions in decreasing order.
    fn rev(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().enumerate().rev().flat_map(|(w, &bits)| {
            let mut bits = bits;
            core::iter::from_fn(move || {
                (bits != 0).then(|| {
                    let top = 63 - bits.leading_zeros() as usize;
                    bits ^= 1 << top;
                    w * 64 + top
                })
            })
        })
    }
}

/// Occurrences of each symbol below `k`.
#[allow(clippy::disallowed_methods)] // one count a symbol of the alphabet
fn counts<T: Symbol>(s: &[T], k: usize) -> Vec<u32> {
    let mut counts = vec![0u32; k];
    for &c in s {
        counts[c.index()] += 1;
    }
    counts
}

/// Where each symbol's bucket starts.
fn heads(counts: &[u32]) -> Vec<u32> {
    let mut sum = 0;
    counts
        .iter()
        .map(|&c| {
            let head = sum;
            sum += c;
            head
        })
        .collect()
}

/// Where each symbol's bucket ends (exclusive).
fn tails(counts: &[u32]) -> Vec<u32> {
    let mut sum = 0;
    counts
        .iter()
        .map(|&c| {
            sum += c;
            sum
        })
        .collect()
}

/// `i` as a suffix array entry (texts are shorter than `u32::MAX`).
#[inline(always)]
#[allow(clippy::cast_possible_truncation)]
fn to_u32(i: usize) -> u32 {
    i as u32
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use alloc::vec::Vec;
    use super::suffix_array;

    /// The suffix array by sorting the suffixes.
    fn naive(text: &[u8]) -> Vec<u32> {
        let mut sa: Vec<u32> = (0..u32::try_from(text.len()).unwrap_or(0)).collect();
        sa.sort_by(|&a, &b| text[a as usize..].cmp(&text[b as usize..]));
        sa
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

    /// A text whose array passes what a `Vec` holds is refused as too long (32-bit targets: 2^29
    /// bytes, 2 GiB of array; it panicked with "capacity overflow"). Address space only.
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[should_panic(expected = "text too long")]
    fn texts_whose_array_a_vec_cannot_hold_are_too_long() {
        let _ = suffix_array(&vec![0; 1 << 29]);
    }

    #[test]
    fn small() {
        for text in [&b""[..], b"a", b"aa", b"ab", b"ba", b"banana", b"mississippi", b"aaaaaaaa", b"abababab", b"zyxwvu"] {
            assert_eq!(suffix_array(text), naive(text), "{text:?}");
        }
    }

    #[test]
    fn random_like_naive() {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        // Miri runs 60 rounds: every alphabet and both kinds of text, long ones among them.
        for round in 0..if cfg!(miri) { 60 } else { 3000 } {
            let alphabet = [1, 2, 3, 4, 26, 256][round % 6];
            let len = rng.below(if round % 10 == 0 { 2000 } else { 120 });
            // Some texts are repeats of a short piece: deep recursion.
            let piece = 1 + rng.below(9);
            #[allow(clippy::cast_possible_truncation)]
            let text: Vec<u8> = if round % 3 == 0 {
                let unit: Vec<u8> = (0..piece).map(|_| rng.below(alphabet) as u8).collect();
                (0..len).map(|i| unit[i % piece] ^ u8::from(rng.below(50) == 0)).collect()
            } else {
                (0..len).map(|_| rng.below(alphabet) as u8).collect()
            };
            assert_eq!(suffix_array(&text), naive(&text), "{text:?}");
        }
    }

    #[test]
    fn like_divsufsort() {
        let mut rng = Rng(7);
        // Miri runs one text of each kind, of 2,000 to 4,000 bytes.
        for round in 0..if cfg!(miri) { 2 } else { 20 } {
            let len = if cfg!(miri) { 2_000 + rng.below(2_000) } else { 10_000 + rng.below(100_000) };
            #[allow(clippy::cast_possible_truncation)]
            let text: Vec<u8> = (0..len).map(|i| if round % 2 == 0 { (i % 251) as u8 ^ u8::from(rng.below(30) == 0) } else { rng.below(4) as u8 + b'a' }).collect();
            let mut expected = vec![0i32; len];
            divsufsort::sort_in_place(&text, &mut expected);
            let ours: Vec<i32> = suffix_array(&text).into_iter().map(|p| i32::try_from(p).unwrap_or(-1)).collect();
            assert_eq!(ours, expected);
        }
    }

    /// Texts from `PREFETCH_FROM` bytes take the induce scans that fetch ahead (`FAR`), which the
    /// tests above (at most 110,000 bytes) never reach: both kinds of text one byte under the
    /// threshold, at it and past it agree with divsufsort.
    /// (Under Miri, which checks the fetches' unsafe block with it, the random text at the
    /// threshold only, and only when asked: both kinds there ran over half an hour.)
    #[test]
    #[cfg_attr(miri, ignore = "over half an hour under Miri: research/tools/verify/miri.sh runs it in its slow set")]
    fn far_scans_like_divsufsort() {
        let mut rng = Rng(11);
        let lens = if cfg!(miri) { &[super::PREFETCH_FROM][..] } else { &[super::PREFETCH_FROM - 1, super::PREFETCH_FROM, super::PREFETCH_FROM + 4097] };
        for &len in lens {
            for kind in if cfg!(miri) { 1..2 } else { 0..2 } {
                #[allow(clippy::cast_possible_truncation)]
                let text: Vec<u8> = (0..len).map(|i| if kind == 0 { (i % 251) as u8 ^ u8::from(rng.below(30) == 0) } else { rng.below(4) as u8 + b'a' }).collect();
                let mut expected = vec![0i32; len];
                divsufsort::sort_in_place(&text, &mut expected);
                let ours: Vec<i32> = suffix_array(&text).into_iter().map(|p| i32::try_from(p).unwrap_or(-1)).collect();
                assert!(ours == expected, "length {len}, kind {kind}: first difference at {:?}", ours.iter().zip(&expected).position(|(a, b)| a != b));
            }
        }
    }
}
