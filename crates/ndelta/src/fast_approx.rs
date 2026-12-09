//! Approximate copies in the fast layout (its table set 3), for machine code at the fastest
//! level: decoding needs no adaptive model, only table lookups and a few bit decisions per
//! changed field.
//!
//! A base copy first says whether it is exact. Otherwise its changes are found as follows.
//! Positions whose base byte before is *hot* (a byte after which, in this delta, at least one
//! position in ten changes: call opcodes, `ModRM` bytes of addresses) and positions that
//! repeat the distance between the last changes (fields at a fixed stride) are *candidates*.
//! Walking a copy, the decoder finds the next candidate; one decision says whether a change
//! lies in the stretch of other positions before it (then its place in the stretch follows,
//! uniformly), another whether the candidate itself changed. Their probabilities are fixed
//! for the delta and depend on the hot byte, the stride and on whether the position holds a
//! relative reference into a page whose shift is known and differs from the copy's own. Only
//! candidates, about one position in sixteen, cost a decision; finding them is a scan.
//!
//! A changed field is coded with fitted tables: most are 32-bit references whose new value is
//! predicted. A relative reference (a call) changes by its target's shift minus its own, and
//! targets in one page of the base usually moved together, so the last shift learned for the
//! target's page predicts it; an absolute pointer changes by what the last pointer into the
//! same page changed by. Otherwise a field names a recent difference (as in `approx.rs`) or
//! codes its bytes. These predictions after Zucchini's reference tables, without parsing code.

use crate::prelude::*;

use crate::Error;

/// Base pages whose references move together.
const PAGE_BITS: u32 = 12;
/// Recent differences per list.
const WORD_BITS: u32 = 7;
const WORDS: usize = 1 << WORD_BITS;
const WORD: usize = 4;
/// Slots of the encoder's filter of list entries.
const FILTER: usize = 4096;

#[inline]
fn filter_slot(value: u32) -> usize {
    (value.wrapping_mul(0x9E37_79B1) >> 20) as usize
}
/// A byte is hot if at least one in `HOT_SHARE` positions after it starts a changed field;
/// `SPARSE_HOT_SHARE` where fields are sparse (fewer than one per `SPARSE` copied bytes).
const HOT_SHARE: u32 = 5;
const SPARSE_HOT_SHARE: u32 = 10;
const SPARSE: u64 = 64;
/// Where fields are sparse, further hot bytes while there is at most one candidate per
/// `CHECK_SHARE` copied bytes.
const CHECK_SHARE: u64 = 16;
/// Stride repeats where fields are dense.
const DENSE_REPEATS: usize = 2;
/// Distances between the last changed fields that the next field may repeat.
pub(crate) const REPEATS: usize = 4;
/// The longest stretch between candidates.
const MAX_STRETCH: usize = 256;
/// Slots of the hash table of absolute pointer targets.
const ABS_BITS: u32 = 12;

/// Decision contexts of the range-coded stream: exact copies, a change in the stretch before a
/// candidate (by the stretch's length class), the same at a copy's end, then per candidate.
const EXACT: usize = 0;
const STRETCH: usize = 2;
const END: usize = STRETCH + LENGTH_CLASSES;
const HERE: usize = END + LENGTH_CLASSES;
const LENGTH_CLASSES: usize = 16;
/// Candidate contexts per hot byte (and one more for the other candidates): the stride's two
/// bits and whether a reference predicts a change.
const HERE_STATES: usize = (REPEATS + 1) * 2;

/// The field group of gap symbols (`crate::fast::len_code` codes of the distance from the
/// end of the last field, or the copy's start, to the next one; to the copy's end after the
/// last).
pub(crate) const GAP_GROUP: usize = 3;
/// Gap symbols beyond the length codes: the field is at the `1 + j`th position from the
/// walk's offset on whose base byte before is hot and whose reference predicts a change
/// (where there are hot bytes: x86-64's calls, whose shifts the map predicts).
pub(crate) const NEXT_PREDICTED: usize = 4;
pub(crate) const GAP_SYMBOLS: usize = crate::fast::LEN_CODES + NEXT_PREDICTED;
/// The farthest [`Model::next_predicted`] looks.
const PREDICTED_REACH: usize = 1 << 14;

/// Gap contexts: at a copy's start, then by the last field: bytes, a recent difference, a
/// predicted relative, a predicted absolute reference.
pub(crate) const GAP_CONTEXTS: usize = 5;

#[inline]
fn gap_context_after(symbol: usize) -> usize {
    match symbol {
        0 => 1,
        s if s < PREDICTED => 2,
        s => 3 + (s - PREDICTED) % 2,
    }
}

/// Field symbols: 0 bytes follow, `1 + 2 * align + list` a recent difference,
/// `9 + 2 * align + map` a predicted one (map 0 relative, 1 absolute).
pub(crate) const FIELD_SYMBOLS: usize = 17;
const PREDICTED: usize = 9;
/// Field contexts: a change in a stretch, at a candidate, at a candidate with a prediction;
/// where fields are placed by gaps, whether a reference predicts the field times the gap
/// context after the last one.
pub(crate) const CANDIDATE_FIELD_CONTEXTS: usize = 3;
pub(crate) const FIELD_CONTEXTS: usize = CANDIDATE_FIELD_CONTEXTS + 2 * GAP_CONTEXTS;
pub(crate) const INDEX_CONTEXTS: usize = 2;
/// Difference contexts: a field's first byte, then by the previous difference (1, 255, other)
/// and its carry.
pub(crate) const DIFF_CONTEXTS: usize = 7;

/// What the scan and the reference maps know, the same for encoder and decoder.
pub(crate) struct Model {
    /// Decode work counted for [`crate::tune::work`]: inexact copies and their bytes.
    #[cfg(ndelta_knobs)]
    work: core::cell::Cell<[u64; 4]>,
    hot: [bool; 256],
    /// Context index of each byte: its rank among the hot bytes, the number of hot bytes for
    /// the others.
    hot_index: [u16; 256],
    hot_count: usize,
    /// The hot set by nibbles ([`hot_mask`]): per low nibble, the high nibbles 0-7 and 8-15
    /// that are hot with it, as bits.
    hot_nibbles: [[u8; 16]; 2],
    used_repeats: usize,
    /// The start and end of a cached window, and which of its bytes are hot.
    hot_window: core::cell::Cell<(usize, usize, u64)>,
    /// Recent differences and recent target shifts, as rings with their newest entries.
    words: [[u32; WORDS]; 2],
    heads: [usize; 2],
    /// Per list, how many entries hash to each slot (encoder only).
    filter: Option<Box<[[u8; FILTER]; 2]>>,
    /// Per base page, the shift of the targets of relative references into it (plus one; 0:
    /// none).
    relative: Vec<u64>,
    /// Where the targets of relative references may lie: the base length, or an x86-64 ELF
    /// base's image end ([`crate::filter::x86_target_end`]).
    targets: usize,
    /// Absolute pointer targets: (page + 1, difference); a page 0 entry is empty.
    absolute: Vec<(u32, u32)>,
    /// Whether the base is ARM64 code, whose relative references are instruction fields
    /// (`relative` then follows `crate::approx`'s layout for them).
    arm: bool,
    /// The base position and new word of the last ADRP reference learned from.
    adrp: (usize, u32),
    /// Output positions where the last three changed fields started, newest first.
    changes: [usize; REPEATS + 1],
    last_exact: bool,
    /// Fields placed by their distance from the last one (a gap symbol, its low bits in the
    /// range-coded stream) instead of by candidates and their decisions.
    gaps: bool,
    /// The last field's symbol (gap context).
    last_symbol: usize,
    /// The last ARM64 prediction (base position, result), until the maps learn again: a
    /// field's context and its value ask for the same one.
    predicted: core::cell::Cell<(usize, u32, Option<u32>)>,
}

/// The hot-byte mask of a refill (at most 64 bytes), outside the candidate loop: bit `j` set
/// where `bytes[j]` is hot. Sixteen bytes at a time by their nibbles where the processor has
/// SSSE3 (byte shuffles; detected once), else byte by byte: the refills were a fifth of an x86
/// delta's decoding at levels 1 and 2 (4.7 instructions a byte).
#[inline(never)]
fn hot_mask(hot: &[bool; 256], nibbles: &[[u8; 16]; 2], bytes: &[u8]) -> u64 {
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2", feature = "std"))]
    if std::is_x86_feature_detected!("ssse3") {
        let (chunks, tail) = bytes.as_chunks::<16>();
        // SAFETY: SSSE3 was detected above.
        #[allow(unsafe_code)]
        let mask = unsafe { hot_mask_ssse3(nibbles, chunks) };
        // A tail means fewer than four chunks: its shift stays below 64.
        return if tail.is_empty() { mask } else { mask | hot_mask_looked_up(hot, tail) << (16 * chunks.len()) };
    }
    let _ = nibbles;
    hot_mask_looked_up(hot, bytes)
}

/// The hot-byte mask of `chunks` (at most four): a byte is hot where the bit of its high
/// nibble (mod 8) is set in `nibbles[high / 8][low]`.
#[cfg(all(target_arch = "x86_64", target_feature = "sse2", feature = "std"))]
#[target_feature(enable = "ssse3")]
fn hot_mask_ssse3(nibbles: &[[u8; 16]; 2], chunks: &[[u8; 16]]) -> u64 {
    use core::arch::x86_64::{
        __m128i, _mm_and_si128, _mm_andnot_si128, _mm_cmpeq_epi8, _mm_movemask_epi8, _mm_or_si128, _mm_set_epi64x, _mm_set1_epi8,
        _mm_shuffle_epi8, _mm_srli_epi16,
    };
    let load = |b: &[u8; 16]| {
        let word = |at: usize| b[at..].first_chunk::<8>().map_or(0, |w| i64::from_le_bytes(*w));
        _mm_set_epi64x(word(8), word(0))
    };
    let (low_half, high_half) = (load(&nibbles[0]), load(&nibbles[1]));
    // The bit of each high nibble (mod 8).
    let bit = load(&[1, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128]);
    let (fifteen, eight) = (_mm_set1_epi8(15), _mm_set1_epi8(8));
    let mut mask = 0;
    for (k, chunk) in chunks.iter().enumerate() {
        let x: __m128i = load(chunk);
        let low = _mm_and_si128(x, fifteen);
        let high = _mm_and_si128(_mm_srli_epi16(x, 4), fifteen);
        let upper = _mm_cmpeq_epi8(_mm_and_si128(high, eight), eight);
        let row = _mm_or_si128(
            _mm_and_si128(upper, _mm_shuffle_epi8(high_half, low)),
            _mm_andnot_si128(upper, _mm_shuffle_epi8(low_half, low)),
        );
        let want = _mm_shuffle_epi8(bit, high);
        let hit = _mm_cmpeq_epi8(_mm_and_si128(row, want), want);
        #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)] // sixteen bits
        let bits = u64::from(_mm_movemask_epi8(hit) as u16);
        mask |= bits << (16 * k);
    }
    mask
}

/// [`hot_mask`] by looking each byte up in `hot`.
fn hot_mask_looked_up(hot: &[bool; 256], bytes: &[u8]) -> u64 {
    let mut mask = 0;
    let (chunks, tail) = bytes.as_chunks::<8>();
    for (k, chunk) in chunks.iter().enumerate() {
        let bits = u64::from(hot[usize::from(chunk[0])])
            | u64::from(hot[usize::from(chunk[1])]) << 1
            | u64::from(hot[usize::from(chunk[2])]) << 2
            | u64::from(hot[usize::from(chunk[3])]) << 3
            | u64::from(hot[usize::from(chunk[4])]) << 4
            | u64::from(hot[usize::from(chunk[5])]) << 5
            | u64::from(hot[usize::from(chunk[6])]) << 6
            | u64::from(hot[usize::from(chunk[7])]) << 7;
        mask |= bits << (8 * k);
    }
    for (j, &b) in tail.iter().enumerate() {
        mask |= u64::from(hot[usize::from(b)]) << (8 * chunks.len() + j);
    }
    mask
}

#[inline]
fn word_at(data: &[u8], at: usize) -> u32 {
    data.get(at..at + WORD)
        .and_then(|w| w.first_chunk::<WORD>())
        .map_or(0, |w| u32::from_le_bytes(*w))
}

#[inline]
fn length_class(n: usize) -> usize {
    (n.max(1).ilog2() as usize).min(LENGTH_CLASSES - 1)
}

/// Output position minus base position along a copy, as a 32-bit integer.
#[allow(clippy::cast_possible_truncation)]
#[inline]
fn diagonal_shift(src: usize, at: usize) -> u32 {
    at.wrapping_sub(src) as u32
}

/// Difference context of a byte after a changed one: the previous difference and its carry.
#[inline]
fn next_context(prev: u8, before: u8) -> usize {
    let carry = u16::from(before) + u16::from(prev) > 255;
    let class = match prev {
        1 => 0,
        0xff => 1,
        _ => 2,
    };
    1 + class * 2 + usize::from(carry)
}

/// Adds the counted decode work to [`crate::tune::work`].
#[cfg(ndelta_knobs)]
impl Drop for Model {
    fn drop(&mut self) {
        let [n, bytes, cands, fields] = self.work.get();
        if n > 0 {
            crate::tune::work::add("fapx", &[("inexact", n), ("inexact_bytes", bytes), ("cands", cands), ("fields", fields)]);
        }
    }
}

/// [`Model::decisions`] of a model with `hot_count` hot bytes.
pub(crate) const fn decision_count(hot_count: usize) -> usize {
    HERE + (hot_count + 1) * HERE_STATES
}

impl Model {
    #[allow(clippy::disallowed_methods)] // a page of the base's code each: under 0.004 bytes a base byte
    pub(crate) fn new(targets: usize, hot: [bool; 256], repeats: usize) -> Self {
        let mut hot_index = [0u16; 256];
        let mut n = 0;
        for (b, &h) in hot.iter().enumerate() {
            if h {
                hot_index[b] = n;
                n += 1;
            }
        }
        for (b, &h) in hot.iter().enumerate() {
            if !h {
                hot_index[b] = n;
            }
        }
        Self {
            #[cfg(ndelta_knobs)]
            work: core::cell::Cell::new([0; 4]),
            hot,
            hot_index,
            hot_count: usize::from(n),
            hot_nibbles: core::array::from_fn(|half| {
                core::array::from_fn(|low| {
                    (0..8).filter(|&h| hot[(8 * half + h) << 4 | low]).fold(0, |bits, h| bits | 1 << h)
                })
            }),
            used_repeats: repeats,
            hot_window: core::cell::Cell::new((usize::MAX / 2, usize::MAX / 2, 0)),
            words: [[0; WORDS]; 2],
            heads: [0; 2],
            filter: None,
            relative: vec![0; (targets >> PAGE_BITS) + 1],
            targets,
            // Made when first written: most data has no pointers to learn, and zeroing the
            // 32 KB took 8 of a small font decode's 105 page faults.
            absolute: Vec::new(),
            arm: false,
            adrp: (usize::MAX, 0),
            changes: [0; REPEATS + 1],
            last_exact: false,
            gaps: false,
            last_symbol: 0,
            predicted: core::cell::Cell::new((usize::MAX, 0, None)),
        }
    }

    /// Whether a field coded as `symbol` is not learned: where fields are placed by gaps, an
    /// ARM64 reference the relative map predicted (learning it cost a sixth of decoding and
    /// changed sizes by ±0.03%).
    #[inline]
    fn skips_learning(&self, symbol: usize) -> bool {
        self.gaps && self.arm && symbol >= PREDICTED && (symbol - PREDICTED).is_multiple_of(2)
    }

    /// Places fields by gaps (see [`Model::gaps`]).
    pub(crate) fn gaps(mut self, on: bool) -> Self {
        self.gaps = on;
        self
    }

    /// Whether a reference at copy offset `c` predicts a change (for the field context).
    #[inline]
    fn predicts(&self, base: &[u8], src: usize, c: usize, len: usize, shift: u32) -> bool {
        let q = src + c;
        c + WORD <= len
            && if self.arm {
                self.arm_predicted(base, q, shift).is_some()
            } else {
                self.relative_shift(base, q).is_some_and(|s| s != shift)
            }
    }

    /// The copy offsets from `from` on, up to `upto` (exclusive) and at most
    /// [`PREDICTED_REACH`] on, of the first [`NEXT_PREDICTED`] positions whose base byte
    /// before is hot and whose reference predicts a change.
    fn next_predicted(
        &self,
        base: &[u8],
        src: usize,
        (from, upto, len): (usize, usize, usize),
        shift: u32,
        want: usize,
    ) -> [usize; NEXT_PREDICTED] {
        let mut found = [usize::MAX; NEXT_PREDICTED];
        if self.hot_count == 0 {
            return found;
        }
        let end = upto.min(len).min(from.saturating_add(PREDICTED_REACH));
        let mut c = from;
        let mut n = 0;
        while n < want.min(NEXT_PREDICTED) && c < end {
            let first = (src + c).max(1) - 1;
            let Some(p) = self.next_hot(base, first, src + end - 1, src + len - 1) else {
                break;
            };
            c = p + 1 - src;
            if self.predicts(base, src, c, len, shift) {
                found[n] = c;
                n += 1;
            }
            c += 1;
        }
        found
    }

    /// Treats relative references as ARM64 instruction fields, for a base of ARM64 code.
    #[allow(clippy::disallowed_methods)] // a page of the base's code each: under 0.008 bytes a base byte
    pub(crate) fn arm64(mut self, on: bool) -> Self {
        if on {
            self.arm = true;
            let pages = self.relative.len() - 1;
            self.relative = vec![0; 2 * (pages + 2)];
        }
        self
    }

    /// The difference the maps predict for an ARM64 relative reference at `q`, if a change.
    #[inline]
    fn arm_predicted(&self, base: &[u8], q: usize, shift: u32) -> Option<u32> {
        if q + WORD > base.len() {
            return None;
        }
        let (at, with, last) = self.predicted.get();
        if at == q && with == shift {
            return last;
        }
        let d = crate::approx::arm_predict(&self.relative, base, q, word_at(base, q), shift);
        self.predicted.set((q, shift, d));
        d
    }

    /// Decision contexts in use: those of the hot bytes and of the other candidates.
    pub(crate) fn decisions(&self) -> usize {
        decision_count(self.hot_count)
    }

    /// The next candidate at or after copy offset `from` of the copy of `base[src..src +
    /// len]` to output position `at`, or `len`.
    #[inline]
    fn next_candidate(
        &self,
        base: &[u8],
        src: usize,
        from: usize,
        len: usize,
        repeats: [usize; REPEATS],
    ) -> usize {
        // Every `MAX_STRETCH`th position is a candidate too: stretches stay short to scan and
        // to place a change in.
        let mut next = (from + MAX_STRETCH).min(len);
        for k in repeats {
            if k >= from && k < next {
                next = k;
            }
        }
        // Position `k` is hot if `base[src + k - 1]` is.
        let first = (src + from).max(1) - 1;
        let last = (src + next).saturating_sub(1);
        if self.hot_count > 0
            && let Some(at) = self.next_hot(base, first, last, (src + len).saturating_sub(1))
        {
            return at + 1 - src;
        }
        next
    }

    /// The first base position from `first` on, below `last`, of a hot byte. A mask of the
    /// hot bytes among 64 base positions is kept: consecutive searches mostly stay in it.
    #[inline]
    fn next_hot(&self, base: &[u8], first: usize, last: usize, copy_end: usize) -> Option<usize> {
        let mut p = first;
        while p < last {
            let (start, end, mut mask) = self.hot_window.get();
            if p < start || p >= end {
                let end = (p + 64).min(copy_end).min(base.len());
                mask = hot_mask(&self.hot, &self.hot_nibbles, &base[p..end]);
                self.hot_window.set((p, end, mask));
                let found = p + mask.trailing_zeros() as usize;
                if mask != 0 {
                    return (found < last).then_some(found);
                }
                p = end;
                continue;
            }
            let m = mask >> (p - start);
            if m != 0 {
                let found = p + m.trailing_zeros() as usize;
                return (found < last).then_some(found);
            }
            p = end;
        }
        None
    }

    /// The shift a relative reference at base position `q` predicts for its target, if known.
    #[inline]
    fn relative_shift(&self, base: &[u8], q: usize) -> Option<u32> {
        if q + WORD > base.len() {
            return None;
        }
        self.relative_shift_of(q, word_at(base, q))
    }

    /// [`Model::relative_shift`] of the word `v` read at `q`.
    #[inline]
    fn relative_shift_of(&self, q: usize, v: u32) -> Option<u32> {
        #[allow(clippy::cast_possible_wrap)]
        let target = (q + WORD).checked_add_signed(v as i32 as isize)?;
        if target >= self.targets {
            return None;
        }
        let entry = self.relative[target >> PAGE_BITS];
        #[allow(clippy::cast_possible_truncation)]
        (entry != 0).then(|| (entry - 1) as u32)
    }

    #[inline]
    fn absolute_slot(page: u32) -> usize {
        (page.wrapping_mul(0x9E37_79B1) >> (32 - ABS_BITS)) as usize
    }

    #[inline]
    fn absolute_diff(&self, base: &[u8], q: usize) -> Option<u32> {
        if q + WORD > base.len() {
            return None;
        }
        let page = (word_at(base, q) >> PAGE_BITS) + 1;
        // Pages count from 1: an empty slot (or table) matches none.
        let (tag, diff) = self.absolute.get(Self::absolute_slot(page)).copied().unwrap_or((0, 0));
        (tag == page).then_some(diff)
    }

    /// Notes that pointers into `page` (counted from 1) changed by `d`.
    #[inline(always)]
    #[allow(clippy::disallowed_methods)] // constant: 2^`ABS_BITS` pairs
    fn set_absolute(&mut self, page: u32, d: u32) {
        if self.absolute.is_empty() {
            self.absolute = vec![(0, 0); 1 << ABS_BITS];
        }
        self.absolute[Self::absolute_slot(page)] = (page, d);
    }

    /// Learns from the word at base position `q` that changed by `d` on a copy with `shift`.
    fn learn(&mut self, base: &[u8], q: usize, d: u32, shift: u32) {
        if q + WORD > base.len() {
            return;
        }
        self.learn_word(base, q, word_at(base, q), d, shift);
    }

    /// [`Model::learn`] with the base word `v` at `q` known.
    #[inline(always)]
    fn learn_word(&mut self, base: &[u8], q: usize, v: u32, d: u32, shift: u32) {
        if self.arm {
            self.predicted.set((usize::MAX, 0, None));
            let adrp = self.adrp;
            if let Some(learned) =
                crate::approx::arm_learn(&mut self.relative, base, q, (v, d, shift), adrp)
            {
                self.adrp = learned;
            }
            self.set_absolute((v >> PAGE_BITS) + 1, d);
            return;
        }
        #[allow(clippy::cast_possible_wrap)]
        if let Some(target) = (q + WORD).checked_add_signed(v as i32 as isize)
            && target < self.targets
        {
            self.relative[target >> PAGE_BITS] = u64::from(d.wrapping_add(shift)) + 1;
        }
        self.set_absolute((v >> PAGE_BITS) + 1, d);
    }

    /// Makes `value` the most recent entry of list `list` (a ring: the oldest drops out).
    #[inline]
    fn push_word(&mut self, list: usize, value: u32) {
        self.heads[list] = (self.heads[list] + 1) % WORDS;
        let slot = &mut self.words[list][self.heads[list]];
        if let Some(filter) = self.filter.as_mut() {
            filter[list][filter_slot(*slot)] -= 1;
            filter[list][filter_slot(value)] += 1;
        }
        *slot = value;
    }

    /// Lets [`Model::find_recent`] rule out most absent values at once (for encoding).
    pub(crate) fn with_filter(mut self) -> Self {
        let mut filter = Box::new([[0u8; FILTER]; 2]);
        // Every list starts as `WORDS` zeros.
        for f in filter.iter_mut().take(2) {
            #[allow(clippy::cast_possible_truncation)]
            {
                f[filter_slot(0)] = WORDS as u8;
            }
        }
        self.filter = Some(filter);
        self
    }

    /// Makes the entry `index` entries old the newest, the newer ones one older.
    #[inline]
    fn move_to_front(&mut self, list: usize, index: usize) {
        let head = self.heads[list];
        let words = &mut self.words[list];
        let value = words[(head + WORDS - index) % WORDS];
        for i in (1..=index).rev() {
            words[(head + WORDS - i) % WORDS] = words[(head + WORDS + 1 - i) % WORDS];
        }
        words[head] = value;
    }

    /// The entry of list `list` that `index` entries came after it.
    #[inline]
    fn word(&self, list: usize, index: usize) -> u32 {
        self.words[list][(self.heads[list] + WORDS - index % WORDS) % WORDS]
    }

    /// The index of the most recent entry `value` of list `list`, compared 16 at a time.
    fn find_recent(&self, list: usize, value: u32) -> Option<usize> {
        if self
            .filter
            .as_ref()
            .is_some_and(|f| f[list][filter_slot(value)] == 0)
        {
            return None;
        }
        let mut mask = 0u128;
        let (chunks, _) = self.words[list].as_chunks::<16>();
        for (c, chunk) in chunks.iter().enumerate() {
            let mut m = 0u32;
            for (j, &w) in chunk.iter().enumerate() {
                m |= u32::from(w == value) << j;
            }
            mask |= u128::from(m) << (16 * c);
        }
        // Entry `head - i` is bit `WORDS - 1 - i` after the rotation.
        #[allow(clippy::cast_possible_truncation)]
        let rotated = mask.rotate_left((WORDS - 1 - self.heads[list]) as u32);
        (rotated != 0).then(|| rotated.leading_zeros() as usize)
    }

    /// The decision context of the candidate at copy offset `c`, and whether a reference
    /// there predicts a change.
    #[inline]
    fn here_context(
        &self,
        base: &[u8],
        src: usize,
        c: usize,
        len: usize,
        (repeats, shift): ([usize; REPEATS], u32),
    ) -> (usize, bool) {
        let q = src + c;
        let index = if q > 0 {
            usize::from(self.hot_index[usize::from(base[q - 1])])
        } else {
            self.hot_count
        };
        let period = repeats.iter().position(|&r| r == c).map_or(0, |k| k + 1);
        let predicted = self.predicts(base, src, c, len, shift);
        (
            HERE + index * HERE_STATES + period * 2 + usize::from(predicted),
            predicted,
        )
    }

    /// The copy offsets (of a copy to output position `at`) where the distance since the last
    /// change repeats one of the last two distances between changes.
    #[inline]
    fn repeats(&self, at: usize) -> [usize; REPEATS] {
        let c = self.changes;
        let used = self.used_repeats;
        core::array::from_fn(|k| {
            if k < used {
                (c[0] + c[k]).wrapping_sub(c[k + 1]).wrapping_sub(at)
            } else {
                usize::MAX
            }
        })
    }

    #[inline]
    fn record(&mut self, p: usize) {
        // Fields placed by gaps have no stride repeats.
        if !self.gaps {
            self.changes.copy_within(..REPEATS, 1);
            self.changes[0] = p;
        }
    }
}

/// A decision of the range-coded stream.
#[derive(Clone, Copy)]
pub(crate) enum Decision {
    Bit(u16, bool),
    /// A value below the second.
    Uniform(u32, u32),
}

/// What the encoder emits for the fse stream: (group offset from the field group, context,
/// symbol).
pub(crate) type Symbol = (usize, usize, usize);

/// The hot bytes of approximate copies `copies` (base position, new bytes).
/// The hot bytes and the number of stride repeats for approximate copies `copies` (base
/// position, new bytes): where changes are sparse, more candidates cost little decoding time
/// and save their placing in stretches; where they are dense, fewer keep decoding fast.
pub(crate) fn candidates<'a>(
    base: &[u8],
    copies: impl Iterator<Item = (usize, &'a [u8])>,
) -> ([bool; 256], usize) {
    let mut seen = [[0u32; 256]; 2];
    let mut changed = [0u32; 256];
    for (src, new) in copies {
        let source = &base[src..src + new.len()];
        if source == new || src == 0 {
            continue;
        }
        let before = &base[src - 1..src - 1 + new.len()];
        // Every fourth position, in two tables (counted 4 times): enough to rank the bytes.
        for (i, &b) in before.iter().step_by(4).enumerate() {
            seen[i & 1][usize::from(b)] += 4;
        }
        // Only the first byte of a changed field counts: the rest are coded with the field.
        let mut k = 0;
        while k < new.len() {
            k += crate::encode::match_len(&new[k..], &source[k..]);
            if k < new.len() {
                changed[usize::from(before[k])] += 1;
                k += WORD;
            }
        }
    }
    let positions: u64 = seen.iter().flatten().map(|&n| u64::from(n)).sum();
    let fields: u64 = changed.iter().map(|&c| u64::from(c)).sum();
    let sparse = fields * SPARSE <= positions;
    let share = if sparse { SPARSE_HOT_SHARE } else { HOT_SHARE };
    let mut hot: [bool; 256] = core::array::from_fn(|b| {
        let n = seen[0][b] + seen[1][b];
        changed[b] > 0 && changed[b] * share >= n
    });
    if !sparse {
        return (hot, DENSE_REPEATS);
    }
    // Further hot bytes where checking their positions costs less than placing their
    // changes in stretches (8 bits), best first, while the checks stay few: at most one per
    // `CHECK_SHARE` copied bytes.
    let mut checks: u64 = (0..256)
        .filter(|&b| hot[b])
        .map(|b| u64::from(seen[0][b] + seen[1][b]))
        .sum();
    let gains: Vec<(f64, usize)> = (0..256)
        .filter(|&b| !hot[b] && changed[b] > 0)
        .map(|b| {
            let (n, c) = (f64::from(seen[0][b] + seen[1][b]), f64::from(changed[b]));
            let p = c / n;
            let h = -(p * crate::math::log2(p) + (1.0 - p) * crate::math::log2(1.0 - p));
            (c * 8.0 - n * h, b)
        })
        .filter(|&(gain, _)| gain > 0.0)
        .collect();
    // Largest gain first, ties in byte order (`f64::total_cmp`'s order as a `u64`, reversed).
    let order = crate::order_by_key(gains.len(), |k| {
        let bits = gains[k].0.to_bits();
        !(if bits >> 63 == 1 { !bits } else { bits | 1 << 63 })
    });
    for (_, b) in crate::in_order(gains, &order) {
        let n = u64::from(seen[0][b] + seen[1][b]);
        if (checks + n) * CHECK_SHARE > positions {
            break;
        }
        checks += n;
        hot[b] = true;
    }
    (hot, REPEATS)
}

impl Model {
    /// Codes the copy of `base[src..]` that produced `new` at output position `at`.
    #[allow(clippy::disallowed_methods)] // encoder: two decisions or symbols a byte of the approximate copies of one stream at most (`crate::stream_held`)
    pub(crate) fn encode(
        &mut self,
        base: &[u8],
        src: usize,
        new: &[u8],
        at: usize,
        decisions: &mut Vec<Decision>,
        symbols: &mut Vec<Symbol>,
    ) {
        let len = new.len();
        let source = &base[src..src + len];
        let exact = source == new;
        decisions.push(bit(EXACT + usize::from(self.last_exact), !exact));
        self.last_exact = exact;
        if exact {
            return;
        }
        let shift = diagonal_shift(src, at);
        let mut pending: Option<usize> = None;
        let mut k = 0;
        if self.gaps {
            let mut gap_context = 0;
            loop {
                if let Some(s) = pending
                    && s + WORD <= k
                {
                    pending = None;
                    self.learn_missed(base, src, new, s, shift);
                }
                let f = k + crate::encode::match_len(&new[k..], &source[k..]);
                let predicted = f < len && self.predicts(base, src, f, len, shift);
                // A named predicted gap needs a hot preceding byte and a predicted change.
                let next = if self.hot_count > 0 && predicted && f - k < PREDICTED_REACH
                    && src + f > 0 && self.hot[usize::from(base[src + f - 1])] {
                    self.next_predicted(base, src, (k, f + 1, len), shift, NEXT_PREDICTED)
                } else {
                    [usize::MAX; NEXT_PREDICTED]
                };
                if let Some(j) = next.iter().position(|&c| c == f) {
                    symbols.push((GAP_GROUP, gap_context, crate::fast::LEN_CODES + j));
                } else {
                    let (code, bits) = crate::fast::len_code((f - k) as u64);
                    symbols.push((GAP_GROUP, gap_context, code));
                    if bits > 0 {
                        push_uniform(decisions, (f - k) & ((1 << bits) - 1), 1 << bits);
                    }
                    if f >= len {
                        break;
                    }
                }
                let context = CANDIDATE_FIELD_CONTEXTS
                    + 2 * gap_context
                    + usize::from(predicted);
                k = self.encode_field(base, src, at, new, f, context, symbols, &mut pending);
                gap_context = gap_context_after(self.last_symbol);
            }
            if let Some(s) = pending
                && s + WORD <= len
            {
                self.learn_missed(base, src, new, s, shift);
            }
            return;
        }
        while k < len {
            if let Some(s) = pending
                && s + WORD <= k
            {
                pending = None;
                self.learn_missed(base, src, new, s, shift);
            }
            let f = k + crate::encode::match_len(&new[k..], &source[k..]);
            let repeats = self.repeats(at);
            let mut from = k;
            let field_context = loop {
                let c = self.next_candidate(base, src, from, len, repeats);
                let n = c - from;
                if c == len {
                    if n > 0 {
                        decisions.push(bit(END + length_class(n), f < len));
                        if f < len {
                            push_uniform(decisions, f - from, n);
                        }
                    }
                    break 0;
                }
                if f < c {
                    decisions.push(bit(STRETCH + length_class(n), true));
                    push_uniform(decisions, f - from, n);
                    break 0;
                }
                if n > 0 {
                    decisions.push(bit(STRETCH + length_class(n), false));
                }
                let (ctx, predicted) = self.here_context(base, src, c, len, (repeats, shift));
                decisions.push(bit(ctx, c == f));
                if c == f {
                    break 1 + usize::from(predicted);
                }
                from = c + 1;
            };
            if f >= len {
                break;
            }
            k = self.encode_field(base, src, at, new, f, field_context, symbols, &mut pending);
        }
        if let Some(s) = pending
            && s + WORD <= len
        {
            self.learn_missed(base, src, new, s, shift);
        }
    }

    /// Learns the word of a field coded bytewise at copy offset `s`, now that it is known.
    fn learn_missed(&mut self, base: &[u8], src: usize, new: &[u8], s: usize, shift: u32) {
        let d = word_at(new, s).wrapping_sub(word_at(base, src + s));
        self.learn(base, src + s, d, shift);
        self.push_word(0, d);
        if self.arm {
            if let Some(target) = crate::approx::arm_target_shift(base, src + s, d, shift) {
                self.push_word(1, target);
            }
        } else {
            self.push_word(1, d.wrapping_add(shift));
        }
    }

    /// Codes the field that starts with the changed byte at copy offset `f`; returns the copy
    /// offset after what it covered.
    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::disallowed_methods)] // encoder: two decisions or symbols a byte of the approximate copies of one stream at most (`crate::stream_held`)
    fn encode_field(
        &mut self,
        base: &[u8],
        src: usize,
        at: usize,
        new: &[u8],
        f: usize,
        context: usize,
        symbols: &mut Vec<Symbol>,
        pending: &mut Option<usize>,
    ) -> usize {
        let len = new.len();
        let shift = diagonal_shift(src, at);
        let found = self.find_word(base, src, new, f, shift);
        if let Some((symbol, index)) = found {
            let align = (symbol - 1) % 8 / 2;
            let s = f - align;
            symbols.push((0, context, symbol));
            self.last_symbol = symbol;
            let d = word_at(new, s).wrapping_sub(word_at(base, src + s));
            if symbol < PREDICTED {
                let list = (symbol - 1) % 2;
                symbols.push((1, list, index));
                self.move_to_front(list, index);
            }
            if !self.skips_learning(symbol) {
                self.learn(base, src + s, d, shift);
            }
            self.record(at + f);
            return s + WORD;
        }
        symbols.push((0, context, 0));
        self.last_symbol = 0;
        let mut prev = new[f].wrapping_sub(base[src + f]);
        symbols.push((2, 0, usize::from(prev)));
        self.record(at + f);
        let mut j = f + 1;
        while j < len {
            let d = new[j].wrapping_sub(base[src + j]);
            symbols.push((2, next_context(prev, base[src + j - 1]), usize::from(d)));
            if d == 0 {
                break;
            }
            prev = d;
            j += 1;
        }
        *pending = Some(f);
        (j + 1).min(len)
    }

    /// The field symbol (and list index) of a predicted or recent word difference that turns
    /// the base word at copy offset `f - align` into the new one, for a field starting at `f`.
    fn find_word(
        &self,
        base: &[u8],
        src: usize,
        new: &[u8],
        f: usize,
        shift: u32,
    ) -> Option<(usize, usize)> {
        let aligns = || (0..WORD.min(f + 1)).filter(move |&a| f - a + WORD <= new.len());
        let diff = |s: usize| word_at(new, s).wrapping_sub(word_at(base, src + s));
        for align in aligns() {
            let (s, d) = (f - align, diff(f - align));
            let relative = if self.arm {
                self.arm_predicted(base, src + s, shift) == Some(d)
            } else {
                self.relative_shift(base, src + s) == Some(d.wrapping_add(shift))
            };
            if relative {
                return Some((PREDICTED + 2 * align, 0));
            }
            if self.absolute_diff(base, src + s) == Some(d) {
                return Some((PREDICTED + 2 * align + 1, 0));
            }
        }
        for align in aligns() {
            let d = diff(f - align);
            let target = if self.arm {
                crate::approx::arm_target_shift(base, src + f - align, d, shift)
            } else {
                Some(d.wrapping_add(shift))
            };
            for (list, value) in [Some(d), target].into_iter().enumerate() {
                if let Some(i) = value.and_then(|value| self.find_recent(list, value)) {
                    return Some((1 + 2 * align + list, i));
                }
            }
        }
        None
    }
}

/// A decision in context `ctx` (below 65536: the contexts number at most a few thousand).
#[allow(clippy::cast_possible_truncation)]
fn bit(ctx: usize, value: bool) -> Decision {
    Decision::Bit(ctx as u16, value)
}

#[allow(clippy::disallowed_methods)] // encoder: two decisions or symbols a byte of the approximate copies of one stream at most (`crate::stream_held`)
fn push_uniform(decisions: &mut Vec<Decision>, value: usize, n: usize) {
    #[allow(clippy::cast_possible_truncation)]
    decisions.push(Decision::Uniform(value as u32, n as u32));
}

/// Decodes field symbols from the fse stream: (group offset, context) -> symbol.
pub(crate) trait Symbols {
    fn symbol(&mut self, group: usize, ctx: usize) -> Result<usize, Error>;
}

impl Model {
    /// Whether the next copy is exact: the first decision of its differences (none follow if
    /// it is). Read before the copy is placed, so that an exact copy can be placed as any base
    /// copy (a writer's hole); [`Model::decode`] then follows for one that is not.
    #[inline]
    pub(crate) fn exact(&mut self, probs: &[u32], rc: &mut crate::rc::Decoder<'_>) -> bool {
        let exact = !rc.static_bit(probs[EXACT + usize::from(self.last_exact)]);
        self.last_exact = exact;
        exact
    }

    /// Applies the differences of a copy that is not exact ([`Model::exact`] said so) to `out`,
    /// which holds the copied `base[src..]`, at output position `at` (`out` is the copy alone).
    /// Not inlined into the fast layout's decoding loop: inlined, it made the loop's other work
    /// slower (0.6% of light level 1 deltas).
    #[inline(never)]
    pub(crate) fn decode(
        &mut self,
        base: &[u8],
        src: usize,
        out: &mut [u8],
        at: usize,
        (probs, rc): (&[u32], &mut crate::rc::Decoder<'_>),
        fields: &mut impl Symbols,
    ) -> Result<(), Error> {
        let len = out.len();
        #[cfg(ndelta_knobs)]
        {
            let [n, bytes, cands, fields] = self.work.get();
            self.work.set([n + 1, bytes + len as u64, cands, fields]);
        }
        let shift = diagonal_shift(src, at);
        let mut pending: Option<usize> = None;
        let mut k = 0;
        if self.gaps {
            let mut gap_context = 0;
            loop {
                if let Some(s) = pending
                    && s + WORD <= k
                {
                    pending = None;
                    self.learn_missed(base, src, out, s, shift);
                }
                let code = fields.symbol(GAP_GROUP, gap_context)?;
                let f = if code >= crate::fast::LEN_CODES {
                    let j = code - crate::fast::LEN_CODES;
                    let next = self.next_predicted(base, src, (k, len, len), shift, j + 1);
                    next.get(j).copied().filter(|&f| f < len).ok_or(Error::Corrupt)?
                } else {
                    let bits = crate::fast::extra_bits(code);
                    let extra = if bits > 0 { rc.uniform(1 << bits) } else { 0 };
                    usize::try_from(crate::fast::len_value(code, extra))
                        .ok()
                        .and_then(|g| k.checked_add(g))
                        .filter(|&f| f <= len)
                        .ok_or(Error::Corrupt)?
                };
                if f == len {
                    self.finish_copy(base, src, out, pending, shift);
                    return Ok(());
                }
                let context = CANDIDATE_FIELD_CONTEXTS
                    + 2 * gap_context
                    + usize::from(self.predicts(base, src, f, len, shift));
                k = self.decode_field(base, src, at, out, f, context, fields, &mut pending)?;
                gap_context = gap_context_after(self.last_symbol);
            }
        }
        while k < len {
            if let Some(s) = pending
                && s + WORD <= k
            {
                pending = None;
                self.learn_missed(base, src, out, s, shift);
            }
            let repeats = self.repeats(at);
            let mut from = k;
            let (f, context) = loop {
                let c = self.next_candidate(base, src, from, len, repeats);
                let n = c - from;
                if c == len {
                    if n == 0 || !rc.static_bit(probs[END + length_class(n)]) {
                        self.finish_copy(base, src, out, pending, shift);
                        return Ok(());
                    }
                    let u = rc.uniform(n as u64);
                    #[allow(clippy::cast_possible_truncation)]
                    break (from + u as usize, 0);
                }
                if n > 0 && rc.static_bit(probs[STRETCH + length_class(n)]) {
                    let u = rc.uniform(n as u64);
                    #[allow(clippy::cast_possible_truncation)]
                    break (from + u as usize, 0);
                }
                #[cfg(ndelta_knobs)]
                {
                    let w = self.work.get();
                    self.work.set([w[0], w[1], w[2] + 1, w[3]]);
                }
                let (ctx, predicted) = self.here_context(base, src, c, len, (repeats, shift));
                if rc.static_bit(probs[ctx]) {
                    break (c, 1 + usize::from(predicted));
                }
                from = c + 1;
            };
            k = self.decode_field(base, src, at, out, f, context, fields, &mut pending)?;
        }
        self.finish_copy(base, src, out, pending, shift);
        Ok(())
    }

    /// Learns the last field coded bytewise, if its word is in the copy.
    fn finish_copy(
        &mut self,
        base: &[u8],
        src: usize,
        out: &[u8],
        pending: Option<usize>,
        shift: u32,
    ) {
        if let Some(s) = pending
            && s + WORD <= out.len()
        {
            self.learn_missed(base, src, out, s, shift);
        }
    }

    #[allow(clippy::too_many_arguments, clippy::many_single_char_names)]
    #[inline(always)]
    fn decode_field(
        &mut self,
        base: &[u8],
        src: usize,
        at: usize,
        out: &mut [u8],
        f: usize,
        context: usize,
        fields: &mut impl Symbols,
        pending: &mut Option<usize>,
    ) -> Result<usize, Error> {
        let len = out.len();
        let shift = diagonal_shift(src, at);
        #[cfg(ndelta_knobs)]
        {
            let w = self.work.get();
            self.work.set([w[0], w[1], w[2], w[3] + 1]);
        }
        let symbol = fields.symbol(0, context)?;
        if symbol >= FIELD_SYMBOLS {
            return Err(Error::Corrupt);
        }
        self.last_symbol = symbol;
        if symbol > 0 {
            let align = (symbol - 1) % 8 / 2;
            let s = f.checked_sub(align).ok_or(Error::Corrupt)?;
            if s + WORD > len {
                return Err(Error::Corrupt);
            }
            let q = src + s;
            let v = word_at(base, q);
            let d = if symbol >= PREDICTED {
                if (symbol - PREDICTED).is_multiple_of(2) {
                    if self.arm {
                        self.arm_predicted(base, q, shift).ok_or(Error::Corrupt)?
                    } else {
                        self.relative_shift_of(q, v)
                            .ok_or(Error::Corrupt)?
                            .wrapping_sub(shift)
                    }
                } else {
                    self.absolute_diff(base, q).ok_or(Error::Corrupt)?
                }
            } else {
                let list = (symbol - 1) % 2;
                let index = fields.symbol(1, list)?;
                if index >= WORDS {
                    return Err(Error::Corrupt);
                }
                let value = self.word(list, index);
                self.move_to_front(list, index);
                if list == 0 {
                    value
                } else if self.arm {
                    // A shift no branch here can take leaves the word unchanged: rejected.
                    crate::approx::arm_shift_word(base, q, value, shift).unwrap_or(0)
                } else {
                    value.wrapping_sub(shift)
                }
            };
            let word = v.wrapping_add(d);
            let place = &mut out[s..s + WORD];
            let x = word_at(place, 0) ^ word;
            // The bytes before `f` stay as they are, the one at `f` changes.
            #[allow(clippy::cast_possible_truncation)]
            let shift_bits = 8 * align as u32;
            let first_change = x.trailing_zeros();
            if first_change < shift_bits || first_change >= shift_bits + 8 {
                return Err(Error::Corrupt);
            }
            place.copy_from_slice(&word.to_le_bytes());
            self.record(at + f);
            if !self.skips_learning(symbol) {
                self.learn_word(base, q, v, d, shift);
            }
            return Ok(s + WORD);
        }
        let first = fields.symbol(2, 0)?;
        #[allow(clippy::cast_possible_truncation)]
        let mut prev = first as u8;
        if prev == 0 || first > 255 {
            return Err(Error::Corrupt);
        }
        out[f] = out[f].wrapping_add(prev);
        self.record(at + f);
        let mut j = f + 1;
        while j < len {
            let d = fields.symbol(2, next_context(prev, base[src + j - 1]))?;
            if d > 255 {
                return Err(Error::Corrupt);
            }
            if d == 0 {
                break;
            }
            #[allow(clippy::cast_possible_truncation)]
            {
                prev = d as u8;
            }
            out[j] = out[j].wrapping_add(prev);
            j += 1;
        }
        *pending = Some(f);
        Ok((j + 1).min(len))
    }
}

/// `2^(-j / 16)` in 16 bits, `j` 0 to 15 (FORMAT.md, "Approximate copies in the fast layout").
pub(crate) const FRACTION: [u32; 16] = [
    65536, 62757, 60097, 57549, 55109, 52773, 50535, 48393, 46341, 44376, 42495, 40693, 38968,
    37316, 35734, 34219,
];

/// Probability (of a zero, in 16 bits) of each 9-bit decision code: a side bit (which outcome
/// is rare) and the rare one's probability `2^(-q / 16)` for `q` below 256.
pub(crate) fn code_probability(code: u32) -> u32 {
    let q = code & 0xff;
    // q = 0 would be a probability of 1 for the rare side: halve it.
    let rare = ((FRACTION[(q & 15) as usize] >> (q >> 4)) >> 1).clamp(1, 32768);
    if code >> 8 == 1 { 65536 - rare } else { rare }
}

/// The decision code that codes `zeros` zeros and `ones` ones in the fewest bits.
#[allow(clippy::cast_precision_loss)]
pub(crate) fn best_code(zeros: u64, ones: u64) -> u32 {
    static COSTS: crate::sync::Once<Vec<(f64, f64)>> = crate::sync::Once::new();
    let costs = COSTS.get_or_init(|| {
        (0..512)
            .map(|code| {
                let p0 = f64::from(code_probability(code)) / 65536.0;
                (-crate::math::log2(p0), -crate::math::log2(1.0 - p0))
            })
            .collect()
    });
    let (zeros, ones) = (zeros as f64, ones as f64);
    let mut best = (f64::INFINITY, 0);
    for (code, &(zero, one)) in (0u32..).zip(costs) {
        let bits = zeros * zero + ones * one;
        if bits < best.0 {
            best = (bits, code);
        }
    }
    best.1
}

#[cfg(test)]
mod tests {

    /// The hot-byte masks by nibbles equal those looked up, for random hot sets (all sizes)
    /// and every refill length.
    #[test]
    fn hot_masks_by_nibbles_equal_looked_up() {
        use super::{hot_mask, hot_mask_looked_up};
        let mut state = 5u64;
        let mut next = || {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            state.to_le_bytes()[7]
        };
        for count in [0usize, 1, 2, 5, 13, 24, 40, 128, 255, 300] {
            let mut hot = [false; 256];
            for _ in 0..count {
                hot[usize::from(next())] = true;
            }
            let nibbles: [[u8; 16]; 2] = core::array::from_fn(|half| {
                core::array::from_fn(|low| (0..8).filter(|&h| hot[(8 * half + h) << 4 | low]).fold(0, |bits, h| bits | 1 << h))
            });
            for len in 0..=64 {
                let bytes: alloc::vec::Vec<u8> = (0..len).map(|_| next()).collect();
                assert_eq!(hot_mask(&hot, &nibbles, &bytes), hot_mask_looked_up(&hot, &bytes), "{count} {len}");
            }
        }
    }
    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn cached_hot_search_matches_bytes() {
        let base: alloc::vec::Vec<u8> = (0usize..513).map(|i| (i * 73) as u8).collect();
        for selected in 0..259 {
            let hot = core::array::from_fn(|b| match selected {
                256 => false,
                257 => true,
                258 => (b * 17) % 11 < 3,
                _ => b == selected,
            });
            let model = super::Model::new(0, hot, 0);
            for first in 0..base.len() {
                for len in [0, 1, 2, 3, 31, 32, 63, 64, 65, 127, 256, 513] {
                    let last = (first + len).min(base.len());
                    let expected = base[first..last].iter().position(|&b| hot[usize::from(b)]).map(|i| first + i);
                    let copy_end = if len % 3 == 0 { base.len() } else { last };
                    assert_eq!(model.next_hot(&base, first, last, copy_end), expected, "{selected} {first} {last}");
                }
            }
        }
    }
}
