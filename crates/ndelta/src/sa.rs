//! Longest-match search over `base ‖ new` with a suffix array.
//!
//! Every position before the current one in the concatenation (all of the base and the
//! already coded part of the target) is a legal copy source, so the best matches for a
//! target suffix are its nearest such neighbours in suffix order. Their match lengths are
//! running minima of the LCP array, found without comparing any bytes.

use crate::encode::prefetch;
use crate::prelude::*;

/// About 10 bytes of memory per input byte are needed; larger inputs use hashing only.
const MAX_INPUT: usize = 1 << 28;

/// Inputs from this size on start loading a search's lines early ([`SaIndex::prefetch`]):
/// below it the arrays stay in the near caches and the prefetches only cost.
const PREFETCH_FROM: usize = 1 << 17;

pub(crate) struct SaIndex {
    sa: Vec<u32>,
    /// Common prefix lengths, saturated: callers use at most a few hundred bytes of a match.
    lcp: Vec<u16>,
    /// The ranks of the held new positions, in order.
    rank: Vec<u32>,
    base_len: usize,
    /// The new data's stretches the array holds, in order: start, end, and where they start
    /// among the held positions (the text after the base).
    held: Vec<(usize, usize, usize)>,
    /// The stretches it leaves out, which equal the base along one diagonal: start, end, and
    /// the base position of the start; in order of the base positions.
    twins: Vec<(usize, usize, usize)>,
}

/// New stretches that equal the base are left out of the array but for this many bytes at each
/// end inside the data ([`unchanged`]): the parse also searches away from the changes, where it
/// follows another copy of repeating data. On 182 tuning text pairs at level 4, against the whole
/// array: 256 bytes left 133 deltas as they were (worst +6.0%, total +0.16%), 1,024 144 (+1.45%,
/// +0.01%), 2,048 151 (+0.89%, 0.00%) for encode instructions 0.600, 0.615 and 0.638 at the
/// median, 4,096 159 (+0.44%) for 0.691.
const EDGE: usize = 2048;

/// Content-defined anchors: positions whose 8 bytes hash below `1 << (64 - ANCHOR_BITS)`, one
/// in `1 << ANCHOR_BITS`; base and new data agree on them where they agree.
const ANCHOR_BITS: u32 = 6;

/// The stretches of `new` that equal `base` along one diagonal, found from content-defined
/// anchors and the common `prefix` and `suffix`, less `EDGE` bytes at each end inside the data
/// (start, end, base position of the start): the parse searches only near changes, and what
/// such a stretch holds its base twin holds too. None unless they leave out at least half of
/// `new`: where much changed, the array holds all of it.
pub(crate) fn unchanged(base: &[u8], new: &[u8], (prefix, suffix): (usize, usize)) -> Vec<(usize, usize, usize)> {
    let word = |w: &[u8]| w.first_chunk::<8>().map_or(0, |w| u64::from_le_bytes(*w));
    let anchor = |w: &[u8]| word(w).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - ANCHOR_BITS) == 0;
    let mut found = Vec::new();
    if prefix > 0 {
        found.push((0, prefix, 0));
    }
    // What the stretches leave out, and the most the rest of the scan could add.
    let mut left_out = prefix.saturating_sub(EDGE) + suffix.saturating_sub(EDGE);
    let (from, to) = (prefix, new.len() - suffix);
    let enough = |left_out: usize, rest: usize| 2 * (left_out + rest) >= new.len();
    if to - from > 2 * EDGE && base.len() >= 8 && enough(left_out, to - from) {
        // The base's anchors by their bytes: (bytes, position), the first of equal ones kept
        // (in a run of one byte, every position is the same anchor).
        let mut previous = None;
        let mut anchors: Vec<(u64, usize)> = base
            .windows(8)
            .enumerate()
            .filter(|(_, w)| anchor(w) && previous.replace(word(w)) != Some(word(w)))
            .map(|(p, w)| (word(w), p))
            .collect();
        anchors.sort_unstable();
        anchors.dedup_by_key(|a| a.0);
        let mut i = from;
        let mut last = from;
        while enough(left_out, to - i)
            && let Some(k) = new[i..to].windows(8).position(anchor)
        {
            i += k;
            let mut step = 1;
            if let Ok(a) = anchors.binary_search_by_key(&word(&new[i..]), |a| a.0) {
                let b = anchors[a].1;
                let back = crate::encode::common_suffix(&base[..b], &new[last..i]);
                let ahead = crate::encode::match_len(&base[b..], &new[i..to]);
                if back + ahead > 2 * EDGE {
                    left_out += back + ahead - 2 * EDGE;
                    found.push((i - back, i + ahead, b - back));
                    last = i + ahead;
                }
                // Anchors further along the match find no other stretch along it.
                step = ahead.max(1);
            }
            i += step;
        }
    }
    if suffix > 0 {
        found.push((new.len() - suffix, new.len(), base.len() - suffix));
    }
    let mut left = Vec::new();
    for (s, e, b) in found {
        let inner = (if s == 0 { 0 } else { s + EDGE }, if e == new.len() { e } else { e.saturating_sub(EDGE) });
        if inner.0 < inner.1 {
            left.push((inner.0, inner.1, b + inner.0 - s));
        }
    }
    if left.iter().map(|s| s.1 - s.0).sum::<usize>() * 2 < new.len() {
        return Vec::new();
    }
    left
}

/// The common prefix lengths of neighbours in the suffix array `sa` (Kasai et al.), of the text
/// whose bytes `byte` gives, saturated; `rank` is the inverse of `sa`.
#[allow(clippy::cast_possible_truncation)]
fn prefix_lengths(sa: &[u32], rank: &[u32], byte: impl Fn(usize) -> u8) -> Vec<u16> {
    let n = sa.len();
    let mut lcp = vec![0u16; n];
    let mut h = 0usize;
    for (p, &r) in rank.iter().enumerate() {
        let r = r as usize;
        if r == 0 {
            h = 0;
            continue;
        }
        let q = sa[r - 1] as usize;
        while p + h < n && q + h < n && byte(p + h) == byte(q + h) {
            h += 1;
        }
        lcp[r] = u16::try_from(h).unwrap_or(u16::MAX);
        h = h.saturating_sub(1);
    }
    lcp
}

impl SaIndex {
    /// Builds the index over the base and the new data but the stretches `left` (as
    /// [`unchanged`] finds them, in order), or returns `None` if the input is too large for
    /// 32-bit positions.
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn build(base: &[u8], new: &[u8], left: &[(usize, usize, usize)]) -> Option<Self> {
        if base.len() + new.len() > MAX_INPUT {
            return None;
        }
        let mut held = Vec::with_capacity(left.len() + 1);
        let mut text = Vec::with_capacity(base.len() + new.len());
        text.extend_from_slice(base);
        let mut at = 0;
        for (lo, hi) in left.iter().map(|s| (s.0, s.1)).chain([(new.len(), new.len())]) {
            if at < lo {
                held.push((at, lo, text.len() - base.len()));
                text.extend_from_slice(&new[at..lo]);
            }
            at = hi;
        }
        let new_held = text.len() - base.len();
        let mut twins = left.to_vec();
        twins.sort_unstable_by_key(|s| s.2);
        let n = text.len();
        let sa = ndelta_sais::suffix_array(&text);
        let mut rank = vec![0u32; n];
        for (r, &p) in sa.iter().enumerate() {
            rank[p as usize] = r as u32;
        }
        let lcp = if twins.is_empty() {
            // The bytes are compared where they are: the copy would take as much memory as the
            // prefix lengths.
            drop(text);
            prefix_lengths(&sa, &rank, |p| if p < base.len() { base[p] } else { new[p - base.len()] })
        } else {
            // Without the stretches left out, base and text take less than the whole input.
            prefix_lengths(&sa, &rank, |p| text[p])
        };
        rank.drain(..base.len());
        rank.shrink_to_fit();
        debug_assert_eq!(rank.len(), new_held);
        Some(Self {
            sa,
            lcp,
            rank,
            base_len: base.len(),
            held,
            twins,
        })
    }

    /// Starts loading the lines [`SaIndex::matches`] reads first for new position `i`.
    #[inline]
    pub(crate) fn prefetch(&self, i: usize) {
        if self.sa.len() >= PREFETCH_FROM
            && let Some(&r) = if self.twins.is_empty() { self.rank.get(i) } else { self.held_at(i).and_then(|(c, _)| self.rank.get(c)) }
        {
            let r = r as usize;
            for at in [r.saturating_sub(8), r + 8] {
                prefetch(&self.sa, at);
                prefetch(&self.lcp, at);
            }
        }
    }

    /// The index among the held positions of new position `i`, and where its held stretch
    /// ends.
    #[inline]
    fn held_at(&self, i: usize) -> Option<(usize, usize)> {
        let w = self.held.partition_point(|h| h.0 <= i).checked_sub(1)?;
        let (lo, hi, at) = self.held[w];
        (lo..hi).contains(&i).then(|| (at + i - lo, hi))
    }

    /// The new position at index `c` among the held ones, and where its held stretch ends.
    fn held_position(&self, c: usize) -> (usize, usize) {
        let w = self.held.partition_point(|h| h.2 <= c) - 1;
        let (lo, hi, at) = self.held[w];
        (lo + c - at, hi)
    }

    /// The new twin of base position `p` in a stretch left out, and where the stretch ends.
    fn twin(&self, p: usize) -> Option<(usize, usize)> {
        let w = self.twins.partition_point(|t| t.2 <= p).checked_sub(1)?;
        let (lo, hi, b) = self.twins[w];
        (p - b < hi - lo).then_some((lo + p - b, hi))
    }

    /// Pushes `(concat_position, len)` for the closest earlier suffixes in both directions,
    /// up to `per_side` each, with lengths of at least `min_len`; nothing for a new position
    /// the array leaves out. Positions it leaves out are offered as the twins of their base
    /// positions, as the next suffix along.
    /// Target positions before `target_floor` (relative to the new data) are not offered;
    /// `new` is the new data from there on.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn matches(
        &self,
        new: &[u8],
        i: usize,
        target_floor: usize,
        min_len: usize,
        per_side: usize,
        steps: usize,
        out: &mut Vec<(usize, usize)>,
    ) {
        if self.twins.is_empty() {
            self.matches_all(i, target_floor, min_len, (per_side, steps), out);
            return;
        }
        let Some((c, end)) = self.held_at(i) else {
            return;
        };
        // In the text, the held stretch of `i` goes on with the next one: new matches end with it.
        let real = end - i;
        // Offers the suffix at text position `t`, then the twin of a base position; whether the
        // side has all it takes.
        let mut visit = |t: usize, len: usize, found: &mut usize, k: &mut usize| {
            let twin = if t < self.base_len {
                out.push((t, len));
                *found += 1;
                if *found == per_side {
                    return true;
                }
                match self.twin(t) {
                    Some(twin) if *k < steps => {
                        *k += 1;
                        twin
                    }
                    Some(_) => return true,
                    None => return false,
                }
            } else {
                self.held_position(t - self.base_len)
            };
            // A match as long as the array can tell goes on as far as the bytes agree, up to
            // the saturated lengths a whole array would tell.
            let (u, cut) = (twin.0, (twin.1 - twin.0).min(real));
            let mut len = len.min(cut);
            if len == cut && u < i && u >= target_floor {
                let from = |p: usize| new.get(p - target_floor + len..).unwrap_or_default();
                len = (len + crate::encode::match_len(from(u), from(i))).min(usize::from(u16::MAX));
            }
            if u < i && u >= target_floor && len >= min_len {
                out.push((self.base_len + u, len));
                *found += 1;
            }
            *found == per_side
        };
        let r = self.rank[c] as usize;
        let (mut len, mut found, mut k) = (usize::MAX, 0, 0);
        for s in (0..r).rev() {
            len = len.min(self.lcp[s + 1] as usize);
            if len < min_len || k >= steps {
                break;
            }
            k += 1;
            if visit(self.sa[s] as usize, len, &mut found, &mut k) {
                break;
            }
        }
        (len, found, k) = (usize::MAX, 0, 0);
        for s in r + 1..self.sa.len() {
            len = len.min(self.lcp[s] as usize);
            if len < min_len || k >= steps {
                break;
            }
            k += 1;
            if visit(self.sa[s] as usize, len, &mut found, &mut k) {
                break;
            }
        }
    }

    /// [`SaIndex::matches`] where the array holds all of the new data.
    fn matches_all(&self, i: usize, target_floor: usize, min_len: usize, (per_side, steps): (usize, usize), out: &mut Vec<(usize, usize)>) {
        let here = self.base_len + i;
        let floor = self.base_len + target_floor;
        let usable = |p: usize| p < here && (p < self.base_len || p >= floor);
        let r = self.rank[i] as usize;
        let mut len = usize::MAX;
        let mut found = 0;
        for (k, s) in (0..r).rev().enumerate() {
            len = len.min(self.lcp[s + 1] as usize);
            if len < min_len || k >= steps {
                break;
            }
            let p = self.sa[s] as usize;
            if usable(p) {
                out.push((p, len));
                found += 1;
                if found == per_side {
                    break;
                }
            }
        }
        len = usize::MAX;
        found = 0;
        for (k, s) in (r + 1..self.sa.len()).enumerate() {
            len = len.min(self.lcp[s] as usize);
            if len < min_len || k >= steps {
                break;
            }
            let p = self.sa[s] as usize;
            if usable(p) {
                out.push((p, len));
                found += 1;
                if found == per_side {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_without_unchanged_stretches_hold() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        // Few letters, so that matches cross the edits and the stretches left out.
        let base: Vec<u8> = (0..60_000).map(|_| b"abcdefgh"[(next() % 8) as usize]).collect();
        let mut new = base.clone();
        for at in [9_000, 30_000, 47_000] {
            for b in &mut new[at..at + 40] {
                *b = b'x' + (next() % 3) as u8;
            }
        }
        let prefix = crate::encode::match_len(&base, &new);
        let suffix = crate::encode::common_suffix(&base[prefix..], &new[prefix..]);
        let left = unchanged(&base, &new, (prefix, suffix));
        assert!(left.len() >= 3, "{left:?}");
        let sa = SaIndex::build(&base, &new, &left).expect("a small input");
        let mut out = Vec::new();
        let mut targets = 0;
        for i in 0..new.len() {
            out.clear();
            sa.matches(&new, i, 0, 4, 4, 64, &mut out);
            for &(p, len) in &out {
                assert!(len >= 4);
                if p >= base.len() {
                    let p = p - base.len();
                    assert!(p < i && new[p..p + len] == new[i..i + len], "{i} {p} {len}");
                    targets += 1;
                }
            }
        }
        assert!(targets > 0);
    }
}
