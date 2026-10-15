//! Longest-match search over `base ‖ new` with a suffix array.
//!
//! Every position before the current one in the concatenation (all of the base and the
//! already coded part of the target) is a legal copy source, so the best matches for a
//! target suffix are its nearest such neighbours in suffix order. Their match lengths are
//! running minima of the LCP array, found without comparing any bytes.

/// About 10 bytes of memory per input byte are needed; larger inputs use hashing only.
const MAX_INPUT: usize = 1 << 28;

pub(crate) struct SaIndex {
    sa: Vec<i32>,
    /// Common prefix lengths, saturated: callers use at most a few hundred bytes of a match.
    lcp: Vec<u16>,
    rank: Vec<i32>,
    base_len: usize,
}

impl SaIndex {
    /// Builds the index, or returns `None` if the input is too large for 32-bit positions.
    #[allow(
        clippy::cast_sign_loss,
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap
    )]
    pub(crate) fn build(base: &[u8], new: &[u8]) -> Option<Self> {
        let n = base.len() + new.len();
        if n > MAX_INPUT {
            return None;
        }
        let mut text = Vec::with_capacity(n);
        text.extend_from_slice(base);
        text.extend_from_slice(new);
        let mut sa = vec![0i32; n];
        divsufsort::sort_in_place(&text, &mut sa);
        // The bytes are compared where they are: the copy would take as much memory as the
        // prefix lengths.
        drop(text);
        let byte = |p: usize| if p < base.len() { base[p] } else { new[p - base.len()] };
        let mut rank = vec![0i32; n];
        for (r, &p) in sa.iter().enumerate() {
            rank[p as usize] = r as i32;
        }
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
        rank.drain(..base.len());
        rank.shrink_to_fit();
        Some(Self {
            sa,
            lcp,
            rank,
            base_len: base.len(),
        })
    }

    /// Pushes `(concat_position, len)` for the closest earlier suffixes in both directions,
    /// up to `per_side` each, with lengths of at least `min_len`.
    /// Target positions before `target_floor` (relative to the new data) are not offered.
    #[allow(clippy::cast_sign_loss)]
    pub(crate) fn matches(
        &self,
        i: usize,
        target_floor: usize,
        min_len: usize,
        per_side: usize,
        steps: usize,
        out: &mut Vec<(usize, usize)>,
    ) {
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
