//! Soft source weights for the lowest raw bits of fresh copy distances
//! ([`crate::codec::InlineModels::soft`]). A distance's raw bits pick one of a run of
//! consecutive candidate positions, all equally likely to a direct code. The decoder knows
//! the bytes around each candidate, and sources are not spread evenly over them: they start
//! words and lines more often than the positions around them, and the byte before them is
//! three times as often the byte before the copy. So the lowest `LOW_BITS` raw bits code the
//! candidate as one symbol whose frequency is a learned weight of the candidate's cell (the
//! byte before it equal to the one before the copy or not, its class and that of its first
//! byte); with no signal the weights stay equal and the code is the direct one.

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
static CLASS: [u8; 256] = {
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

/// The learned weights of one kind of distance (target or base).
#[derive(Clone, Debug)]
pub(crate) struct Soft {
    /// Per cell, sources found in it, and candidates seen in it times the candidates of
    /// their distance (both in units of one candidate).
    sources: [u32; CELLS],
    seen: [u32; CELLS],
    weight: [u16; CELLS],
    coded: u32,
}

impl Soft {
    #[inline(never)]
    pub(crate) fn new() -> Self {
        Self {
            sources: [START; CELLS],
            seen: [START; CELLS],
            weight: [ONE; CELLS],
            coded: 0,
        }
    }

    /// The cell of the candidate source `p` of `src`, for a copy whose byte before is
    /// `before` (data starts after a newline).
    #[inline]
    #[allow(clippy::cast_possible_truncation)] // below `CELLS`
    pub(crate) fn cell(src: &[u8], p: usize, before: u8) -> u8 {
        let b1 = if p > 0 { src[p - 1] } else { b'\n' };
        u8::from(b1 == before) * (CLASSES * CLASSES) as u8
            + CLASS[usize::from(b1)] * CLASSES as u8
            + CLASS[usize::from(src[p])]
    }

    /// Cumulative weights of the first `n` of `cells`.
    #[inline]
    fn cumulative(&self, cells: &[u8; CANDIDATES], n: usize) -> [u32; CANDIDATES + 1] {
        let mut cum = [0; CANDIDATES + 1];
        for k in 0..n {
            let c = cells[k];
            cum[k + 1] = cum[k] + if c == NONE { 0 } else { u32::from(self.weight[usize::from(c)]) };
        }
        cum
    }

    /// Codes candidate `low` of the first `n` of `cells` (a live one).
    pub(crate) fn encode(&mut self, enc: &mut crate::rc::Encoder, cells: &[u8; CANDIDATES], n: usize, low: usize) {
        let cum = self.cumulative(cells, n);
        enc.frequency(cum[low], cum[low + 1] - cum[low], cum[n]);
        self.learn(cells, n, low);
    }

    /// Decodes a candidate of the first `n` of `cells`; none if no candidate is live.
    pub(crate) fn decode(&mut self, dec: &mut crate::rc::Decoder<'_>, cells: &[u8; CANDIDATES], n: usize) -> Option<usize> {
        let cum = self.cumulative(cells, n);
        if cum[n] == 0 {
            return None;
        }
        let (r, at) = dec.frequency(cum[n]);
        // The candidate whose share holds `at` (the first that ends after it: a live one).
        let low = (0..n).find(|&k| at < cum[k + 1]).unwrap_or(0);
        dec.take(r, cum[low], cum[low + 1] - cum[low]);
        self.learn(cells, n, low);
        Some(low)
    }

    /// Learns that the source was candidate `low` of the first `n` of `cells`.
    fn learn(&mut self, cells: &[u8; CANDIDATES], n: usize, low: usize) {
        let mut live = 0;
        for &c in &cells[..n] {
            if c != NONE {
                live += 1;
                let c = usize::from(c);
                self.seen[c] += 1;
                if self.seen[c] >= HALVE_AT {
                    self.seen[c] /= 2;
                    self.sources[c] = self.sources[c].div_ceil(2);
                }
            }
        }
        let q = usize::from(cells[low]);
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
    fn candidates_decode_as_coded_and_sources_gain_weight() {
        let mut x = 5u32;
        let mut next = || {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (x >> 16) as usize
        };
        let mut picks = Vec::new();
        let (mut enc, mut soft) = (crate::rc::Encoder::new(Vec::new()), Soft::new());
        for _ in 0..2000 {
            let n = 1 << (1 + next() % 4);
            let mut cells = [NONE; CANDIDATES];
            for c in &mut cells[..n] {
                *c = if next() % 5 == 0 { NONE } else { u8::try_from(next() % CELLS).unwrap_or(0) };
            }
            // Sources mostly in cell 3 where there is one, else anywhere live.
            let live: Vec<usize> = (0..n).filter(|&k| cells[k] != NONE).collect();
            let Some(&any) = live.first() else { continue };
            let low = live.iter().copied().find(|&k| cells[k] == 3).unwrap_or(any);
            soft.encode(&mut enc, &cells, n, low);
            picks.push((cells, n, low));
        }
        assert!(soft.weight[3] > 4 * ONE, "the sources' cell learns its weight");
        let data = enc.finish(0);
        let (mut dec, mut soft) = (crate::rc::Decoder::new(&data), Soft::new());
        for (cells, n, low) in picks {
            assert_eq!(soft.decode(&mut dec, &cells, n), Some(low));
        }
        assert_eq!(Soft::new().decode(&mut crate::rc::Decoder::new(&data), &[NONE; CANDIDATES], 4), None);
    }
}
