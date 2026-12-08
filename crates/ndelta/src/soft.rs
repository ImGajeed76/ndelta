//! Soft source weights for the lowest raw bits of fresh copy distances
//! ([`crate::codec::InlineModels::soft`]). A distance's raw bits pick one of a run of
//! consecutive candidate positions, all equally likely to a direct code. The decoder knows
//! the bytes around each candidate, and sources are not spread evenly over them: they start
//! words and lines more often than the positions around them, and the byte before them is
//! three times as often the byte before the copy. So the lowest `LOW_BITS` raw bits code the
//! candidate as one symbol whose frequency is a learned weight of the candidate's cell (the
//! byte before it equal to the one before the copy or not, its class and that of its first
//! byte); with no signal the weights stay equal and the code is the direct one.
#![allow(clippy::disallowed_methods)] // C21 roll-out: this module's growth is not yet through crate::grow

/// Raw bits of a distance coded by weight (the others stay direct).
pub(crate) const LOW_BITS: u32 = 4;
/// Candidates of the lowest raw bits.
pub(crate) const CANDIDATES: usize = 1 << LOW_BITS;
/// A position that is no candidate (outside the data).
pub(crate) const NONE: u8 = u8::MAX;
const CLASSES: usize = 7;
const CELLS: usize = 2 * CLASSES * CLASSES;
/// A weight of 1 (no enrichment); weights are kept between 1 and `MAX_WEIGHT`, so that 16 of
/// them total at most `1 << 16`.
const ONE: u16 = 256;
const MAX_WEIGHT: u32 = 4095;
/// Each cell's counts start as if this many candidates had been seen in it, with the sources
/// they would hold if all were alike.
const START: u32 = 16;
/// Every cell's weight is recomputed after this many coded distances (the source's own cell
/// after each).
const REFRESH: u32 = 16;
/// A cell's counts are halved once its candidates reach this.
const HALVE_AT: u32 = 1 << 16;

/// Byte classes: lower case, upper case, digit, space or tab, newline, high, other.
#[allow(clippy::cast_possible_truncation)] // bytes
pub(crate) static CLASS: [u8; 256] = {
    let mut c = [6u8; 256];
    let mut b = 0;
    while b < 256 {
        c[b] = match b as u8 {
            b'a'..=b'z' => 0,
            b'A'..=b'Z' => 1,
            b'0'..=b'9' => 2,
            b' ' | b'\t' => 3,
            b'\n' => 4,
            128.. => 5,
            _ => 6,
        };
        b += 1;
    }
    c
};

/// Where a distance's candidates are: in `src`, `from - d` for distance `d` (target copies,
/// `back`) or `from + d`, none outside `src`.
#[derive(Clone, Copy)]
pub(crate) struct Candidates<'a> {
    pub(crate) src: &'a [u8],
    pub(crate) from: usize,
    pub(crate) back: bool,
    /// The byte before the copy.
    pub(crate) before: u8,
}

impl Candidates<'_> {
    /// The live ones among distances `lo + k` for `k` below `n`: a range of `k`.
    fn live(self, lo: usize, n: usize) -> (usize, usize) {
        let len = self.src.len();
        if self.back {
            // `from - lo - k` in `0..len`.
            let Some(top) = self.from.checked_sub(lo) else { return (0, 0) };
            let end = n.min(top + 1);
            ((top + 1).saturating_sub(len).min(end), end)
        } else {
            (0, n.min(len.saturating_sub(self.from.saturating_add(lo))))
        }
    }

    /// The cells of distances `lo + k` for `k` below `n`, and the range of the live ones.
    #[allow(clippy::cast_possible_truncation)] // below `CELLS`
    fn cells(self, lo: usize, n: usize) -> ([u8; CANDIDATES], (usize, usize)) {
        let mut cells = [NONE; CANDIDATES];
        let (a, b) = self.live(lo, n);
        let (a, b) = (a.min(CANDIDATES), b.min(CANDIDATES));
        if a >= b {
            return (cells, (a, b));
        }
        let cell = |b1: u8, b0: u8| u8::from(b1 == self.before) * (CLASSES * CLASSES) as u8 + CLASS7[usize::from(b1)] + CLASS[usize::from(b0)];
        // The candidates' positions are `first..=last`; each with the byte before it.
        let (first, last) = if self.back { (self.from - lo - (b - 1), self.from - lo - a) } else { (self.from + lo + a, self.from + lo + (b - 1)) };
        let (pairs, start) = if first == 0 {
            (&self.src[..=last], Some(cell(b'\n', self.src[0])))
        } else {
            (&self.src[first - 1..=last], None)
        };
        let out = &mut cells[a..b];
        let mut cut = |i: usize, c: u8| out[if self.back { out.len() - 1 - i } else { i }] = c;
        let mut i = 0;
        if let Some(c) = start {
            cut(0, c);
            i = 1;
        }
        for w in pairs.windows(2) {
            cut(i, cell(w[0], w[1]));
            i += 1;
        }
        (cells, (a, b))
    }
}

/// [`CLASS`] times the classes.
#[allow(clippy::cast_possible_truncation)]
pub(crate) static CLASS7: [u8; 256] = {
    let mut c = [0u8; 256];
    let mut b = 0;
    while b < 256 {
        c[b] = CLASS[b] * CLASSES as u8;
        b += 1;
    }
    c
};

/// The learned weights of one kind of distance (target or base). Arrays have a slot for
/// every cell value, [`NONE`]'s weight 0.
#[derive(Clone, Debug)]
pub(crate) struct Soft {
    /// Per cell, sources found in it, and candidates seen in it times the candidates of
    /// their distance (both in units of one candidate).
    sources: [u32; 256],
    seen: [u32; 256],
    weight: [u16; 256],
    pub(crate) coded: u32,
}

impl Soft {
    #[inline(never)]
    pub(crate) fn new() -> Self {
        let mut weight = [0; 256];
        weight[..CELLS].fill(ONE);
        Self {
            sources: [START; 256],
            seen: [START; 256],
            weight,
            coded: 0,
        }
    }

    /// Cumulative weights of the first `n` of `cells`.
    #[inline]
    fn cumulative(&self, cells: &[u8; CANDIDATES], n: usize) -> [u32; CANDIDATES + 1] {
        let mut cum = [0; CANDIDATES + 1];
        for k in 0..n {
            cum[k + 1] = cum[k] + u32::from(self.weight[usize::from(cells[k])]);
        }
        cum
    }

    /// Codes the distance `lo + low` of the `n` from `lo` at `at` (a live one).
    pub(crate) fn encode(&mut self, enc: &mut crate::rc::Encoder, at: Candidates<'_>, (lo, n): (usize, usize), low: usize) {
        let (cells, live) = at.cells(lo, n);
        let cum = self.cumulative(&cells, n);
        enc.frequency(cum[low], cum[low + 1] - cum[low], cum[n]);
        self.learn(&cells, live, low);
    }

    /// Decodes which of the `n` distances from `lo` at `at` it is; none if no candidate is
    /// live.
    pub(crate) fn decode(&mut self, dec: &mut crate::rc::Decoder<'_>, at: Candidates<'_>, (lo, n): (usize, usize)) -> Option<usize> {
        let (cells, live) = at.cells(lo, n);
        let cum = self.cumulative(&cells, n);
        if cum[n] == 0 {
            return None;
        }
        let (r, point) = dec.frequency(cum[n]);
        // The candidate whose share holds `point` (the first that ends after it: a live one).
        let low = (0..n).find(|&k| point < cum[k + 1]).unwrap_or(0);
        dec.take(r, cum[low], cum[low + 1] - cum[low]);
        self.learn(&cells, live, low);
        Some(low)
    }

    /// Price of coding the distance `lo + low` of the `n` from `lo` at `at` (in
    /// [`crate::rc::PRICE_FRAC`] units), as if the other live candidates weighed [`ONE`] (on
    /// average they do: a cell's weight is its sources over its candidates). Over the live
    /// candidates' own weights the deltas came out 0.15% smaller at level 4 and 0.02% larger
    /// at level 6 (tuning text), for four times the encoding time this adds.
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)] // at most 16 live
    pub(crate) fn price(&self, at: Candidates<'_>, (lo, n): (usize, usize), low: usize) -> i32 {
        let (a, b) = at.live(lo, n);
        let p = if at.back { at.from - lo - low } else { at.from + lo + low };
        let b1 = if p == 0 { b'\n' } else { at.src[p - 1] };
        let cell = usize::from(b1 == at.before) * CLASSES * CLASSES + usize::from(CLASS7[usize::from(b1)] + CLASS[usize::from(at.src[p])]);
        let own = u32::from(self.weight[cell]);
        crate::rc::log2_fixed(((b - a) as u32 * u32::from(ONE)).max(own)) as i32 - crate::rc::log2_fixed(own) as i32
    }

    /// Learns that the source was candidate `low` of `cells`, whose live ones are `a..b`.
    fn learn(&mut self, cells: &[u8; CANDIDATES], (a, b): (usize, usize), low: usize) {
        for &c in &cells[a..b] {
            let c = usize::from(c);
            self.seen[c] += 1;
            if self.seen[c] >= HALVE_AT {
                self.seen[c] /= 2;
                self.sources[c] = self.sources[c].div_ceil(2);
            }
        }
        let q = usize::from(cells[low]);
        // `b - a` is at most `CANDIDATES`.
        #[allow(clippy::cast_possible_truncation)]
        let live = (b - a) as u32;
        self.sources[q] += live;
        self.coded += 1;
        if self.coded.is_multiple_of(REFRESH) {
            self.refresh();
        } else {
            self.weight[q] = self.weight_of(q);
        }
    }

    /// Recomputes every cell's weight.
    #[inline(never)]
    fn refresh(&mut self) {
        for c in 0..CELLS {
            self.weight[c] = self.weight_of(c);
        }
    }

    #[allow(clippy::cast_possible_truncation)]
    fn weight_of(&self, c: usize) -> u16 {
        // At most `MAX_WEIGHT`.
        (self.sources[c] * u32::from(ONE) / self.seen[c]).clamp(1, MAX_WEIGHT) as u16
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prelude::*;

    #[test]
    fn distances_decode_as_coded_and_sources_gain_weight() {
        let mut x = 5u32;
        let mut next = || {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (x >> 16) as usize
        };
        let src: Vec<u8> = (0..4096).map(|_| b"ab \nZ9."[next() % 7]).collect();
        let mut picks = Vec::new();
        let (mut enc, mut soft) = (crate::rc::Encoder::new(Vec::new()), Soft::new());
        for _ in 0..3000 {
            let (n, from, back) = (1 << (1 + next() % 4), next() % 4200, next() % 2 == 0);
            let at = Candidates { src: &src, from, back, before: b' ' };
            let lo = (32 + next() % 64) & !(n - 1);
            let (cells, (a, b)) = at.cells(lo, n);
            if a == b {
                assert_eq!(soft.decode(&mut crate::rc::Decoder::new(&[0; 8]), at, (lo, n)), None);
                continue;
            }
            // Sources after a space where there is one.
            let low = (a..b).find(|&k| cells[k] >= 49).unwrap_or(a);
            soft.encode(&mut enc, at, (lo, n), low);
            picks.push((from, back, lo, n, low));
        }
        assert!(soft.weight[49..].iter().any(|&w| w > 2 * ONE), "the sources' cells gain weight");
        let data = enc.finish(0);
        let (mut dec, mut soft) = (crate::rc::Decoder::new(&data), Soft::new());
        for (from, back, lo, n, low) in picks {
            let at = Candidates { src: &src, from, back, before: b' ' };
            assert_eq!(soft.decode(&mut dec, at, (lo, n)), Some(low));
        }
    }
}
