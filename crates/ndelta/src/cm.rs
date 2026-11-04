//! Context mixing for the literals of level 6: the mixed model's order-1 tree and second tree
//! (for text the seeded order-2 one), an order-3 tree (hashed; for text seeded from the base
//! sample like order 2) and a word model, combined by a logistic mixer and refined by an
//! adaptive probability map, as in lpaq1 (M. Mahoney). Probabilities are of a zero bit, `PROB_BITS` wide, as in `rc`; all
//! arithmetic is in integers, so that encoder and decoder agree.

use crate::prelude::*;

use crate::rc::{PROB_BITS, Prob};

/// Points of the logistic function `4096 / (1 + e^-x)` at `x` = −16 … 16 (in 1/8 steps of the
/// stretched domain's 1/256 units, every 128).
const SQUASH_POINTS: [i32; 33] = [
    1, 2, 3, 6, 10, 16, 27, 45, 73, 120, 194, 310, 488, 747, 1101, 1546, 2047, 2549, 2994, 3348,
    3607, 3785, 3901, 3975, 4022, 4050, 4068, 4079, 4085, 4089, 4092, 4093, 4094,
];

/// The logistic function of `x` (in 1/256 units, clamped to ±2047), as a probability.
#[allow(clippy::cast_sign_loss)]
const fn squash(x: i32) -> i32 {
    if x > 2047 {
        return 4095;
    }
    if x < -2047 {
        return 1;
    }
    let w = x & 127;
    let i = ((x >> 7) + 16) as usize;
    (SQUASH_POINTS[i] * (128 - w) + SQUASH_POINTS[i + 1] * w + 64) >> 7
}

/// The inverse of [`squash`]: `ln(p / (1 - p))` in 1/256 units, per probability; built on
/// first use (8 KB a decoder needs only for level 6).
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn stretch_table() -> &'static [i16; 4096] {
    static TABLE: crate::sync::Once<Box<[i16; 4096]>> = crate::sync::Once::new();
    TABLE.get_or_init(|| {
        let mut t = Box::new([2047i16; 4096]);
        let mut next = 0usize;
        for x in -2047..=2047 {
            let v = squash(x) as usize;
            while next <= v {
                t[next] = x as i16;
                next += 1;
            }
        }
        t
    })
}

#[inline(always)]
fn stretch(table: &[i16; 4096], p: u32) -> i32 {
    i32::from(table[(p as usize) & 4095])
}

/// Inputs of the mixer: the three orders' and the word model's stretched probabilities and a
/// bias.
const INPUTS: usize = 5;
/// Log2 of the word model's cells, in nibble slots as the order-3 ones (fair3 tuning at level
/// 6: 2^20 +0.15%, 2^18 +0.31%). The word model gained −0.80%; orders 4 and 6 hashed the same
/// way gained nothing beside it (−0.59% with all three).
const WORD_BITS: u32 = 22;
/// Weight sets: by the depth of the bit in its byte, whether it is a matched-literal node and
/// how often the order-3 cell was updated (0, 1–2, more).
const SETS: usize = 48;
/// Log2 of the mixer's learning rate divisor (fair3 tuning at level 6: 1/1024 was 0.3% and
/// 1/4096 0.1% larger than 1/2048; slower helps long jumps, faster commit edits).
const LEARNING_SHIFT: u32 = 11;
/// Log2 of the APM's adaptation rate divisor.
const APM_RATE: u32 = 7;
/// Quarters of the final probability that come from the APM (2 and 1: +0.05%, +0.07%).
const APM_SHARE: i32 = 3;
/// Initial weight of each order (16.16 fixed point): their average.
const WEIGHT_START: i32 = 65536 / 3;
/// Log2 of the order-3 cells (2 bytes each), in slots of 16 per context and half byte: the
/// first four bits' nodes, or the last four's after a high half (as lpaq1's nibble slots;
/// fair3 tuning at level 6: −0.25% against a tree of 256 cells per context in the same 8 MB,
/// 2^20 cells +0.15% but a sixth faster to decode).
const O3_BITS: u32 = 22;

/// Cells of the hashed tables for `len` bytes of input: 32 per input byte (rounded up to a
/// power of two), at least 2^16, at most `O3_BITS`/`WORD_BITS`. Smaller inputs fill fewer, and
/// each page of a fresh table costs a fault when first touched: fair5 documents 0→4 at level 6
/// decode 13% faster than with full tables (fair3 tuning +0.01%; 16 per byte −25%, +0.05%).
pub(crate) fn table_bits(len: usize) -> u32 {
    (len.max(1).next_power_of_two().ilog2() + TABLE_EXTRA_BITS).clamp(16, O3_BITS.max(WORD_BITS))
}

/// See [`table_bits`].
const TABLE_EXTRA_BITS: u32 = 5;
/// Interpolation points of the APM per context.
const APM_POINTS: usize = 33;
/// The APM's cells of one byte before: one context per tree node.
const APM_BLOCK: usize = 256 * APM_POINTS;
/// The APM's starting values: the probabilities at its points (×16).
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_possible_wrap)]
const APM_START: [u16; APM_POINTS] = {
    let mut row = [0u16; APM_POINTS];
    let mut j = 0;
    while j < APM_POINTS {
        row[j] = (squash((j as i32 - 16) * 128) * 16) as u16;
        j += 1;
    }
    row
};
/// Weight of the order-2 probability against the sample's counts in an order-3 seed.
const O3_SEED_WEIGHT: u32 = 1;
/// Most updates an order-3 seed counts as.
const O3_SEED_COUNT: u32 = 2;

/// The model's state besides the mixed model's two trees.
#[derive(Clone, Debug)]
pub(crate) struct Cm {
    o3_bits: u32,
    word_bits: u32,
    o3: Vec<Prob>,
    /// Bit trees in the context of the word before (hashed): its letters and digits, lower
    /// case, up to ten bytes back; after another byte, the context of none.
    words: Vec<Prob>,
    weights: Vec<i32>,
    /// The APM's cells as offsets from `APM_START` (wrapping): zeroed memory is the start.
    /// One block of `APM_BLOCK` per byte before, zeroed when first used (all 256 zeroed up
    /// front took 4.3 MB: on small inputs most of the model's set-up).
    apm: Vec<u16>,
    /// Per byte before, one plus the index of its block in `apm`; 0 while it has none.
    apm_blocks: [u16; 256],
    /// Current byte: start of its order-3 cells, of the APM block of the byte before, and the
    /// sample's followers of its three bytes once looked up (and their cumulative counts
    /// when there are many).
    o3_context: u32,
    word_context: u32,
    apm_block: usize,
    followers: Vec<u8>,
    looked_up: bool,
    cumulative: Option<Box<[u16; 257]>>,
    stretch: &'static [i16; 4096],
}

/// One bit's prediction, kept for the update.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Prediction {
    pub(crate) p: u32,
    st: [i32; INPUTS],
    set: usize,
    mixed: i32,
    apm_at: usize,
    apm_point: usize,
    o3_at: usize,
    o3: Prob,
    word_at: usize,
    word: Prob,
}

impl Cm {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_possible_wrap)]
    /// A mixer for `len` bytes of input: its hashed tables have `2^table_bits(len)` cells.
    pub(crate) fn new(len: usize) -> Self {
        let bits = table_bits(len);
        let mut weights = vec![0; SETS * INPUTS];
        for set in weights.chunks_mut(INPUTS) {
            set[..3].fill(WEIGHT_START);
        }
        Self {
            o3: vec![0; 1 << bits.min(O3_BITS)],
            words: vec![0; 1 << bits.min(WORD_BITS)],
            o3_bits: bits.min(O3_BITS),
            word_bits: bits.min(WORD_BITS),
            weights,
            apm: Vec::with_capacity(256 * APM_BLOCK),
            apm_blocks: [0; 256],
            o3_context: 0,
            word_context: 0,
            apm_block: 0,
            followers: Vec::new(),
            looked_up: false,
            cumulative: None,
            stretch: stretch_table(),
        }
    }

    /// Starts a byte after `before`, `earlier` and `older` (the bytes one and two back, and
    /// the eight before those, nearest lowest).
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn begin(&mut self, (before, earlier, older): (u8, u8, u64)) {
        let ctx = u32::from(before) | u32::from(earlier) << 8 | (older as u32 & 0xff) << 16;
        self.o3_context = ctx.wrapping_add(1).wrapping_mul(0x2545_f491);
        let history = [before, earlier].into_iter().chain((0..8).map(|k| (older >> (8 * k)) as u8));
        let word = history
            .take_while(|b| b.is_ascii_alphanumeric() || *b >= 0x80)
            .fold(0u32, |h, b| (h ^ u32::from(b.to_ascii_lowercase())).wrapping_mul(0x0100_0193));
        self.word_context = word.wrapping_add(0x9e37_79b9).wrapping_mul(0x2545_f491);
        let block = &mut self.apm_blocks[usize::from(before)];
        if *block == 0 {
            self.apm.resize(self.apm.len() + APM_BLOCK, 0);
            *block = (self.apm.len() / APM_BLOCK) as u16;
        }
        self.apm_block = (usize::from(*block) - 1) * APM_BLOCK;
        self.looked_up = false;
        self.cumulative = None;
    }

    /// Predicts the bit at tree cell `index` from the order-1 and order-2 probabilities;
    /// `followers` lists what followed the byte's order-3 context in the sample, looked up
    /// when an order-3 cell starts.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub(crate) fn predict(
        &mut self,
        p1: u32,
        p2: u32,
        index: usize,
        followers: impl FnOnce(&mut Vec<u8>),
    ) -> Prediction {
        let node = index & 0xff;
        let depth = (node as u32).ilog2();
        let (half, id) = if depth < 4 {
            (0, node)
        } else {
            let low = depth - 4;
            (node >> low, (node & ((1 << low) - 1)) | 1 << low)
        };
        let slot = (self.o3_context ^ half as u32).wrapping_mul(0x9e37_79b1) >> (32 - (self.o3_bits - 4));
        let o3_at = (slot as usize) << 4 | id;
        let mut o3 = self.o3[o3_at];
        if o3 == 0 {
            // The order-1 node knows a literal almost never equals the match byte.
            o3 = if index >= 0x100 && node >= 0x80 {
                crate::rc::make_prob(p2 as u16, 0)
            } else {
                if !self.looked_up {
                    self.followers.clear();
                    followers(&mut self.followers);
                    self.looked_up = true;
                }
                let (zeros, total) = self.counts(node);
                seed(zeros, total, p2)
            };
        }
        let p3 = crate::rc::get(o3);
        let word_slot =
            (self.word_context ^ half as u32).wrapping_mul(0x9e37_79b1) >> (32 - (self.word_bits - 4));
        let word_at = (word_slot as usize) << 4 | id;
        let word = match self.words[word_at] {
            // A new cell starts from the order-3 probability.
            0 => crate::rc::make_prob(p3 as u16, 0),
            cell => cell,
        };
        let t = self.stretch;
        let st = [stretch(t, p1), stretch(t, p2), stretch(t, p3), 256, stretch(t, crate::rc::get(word))];
        // How far the order-3 cell can be trusted: unseen in the sample, young, settled
        // (fair3 tuning at level 6: −0.3% against one set per depth).
        let confidence = match o3 >> PROB_BITS {
            0 => 0,
            1 | 2 => 1,
            _ => 2,
        };
        let set = (node.ilog2() as usize) | usize::from(index >= 0x100) << 3 | confidence << 4;
        let w = &self.weights[set * INPUTS..set * INPUTS + INPUTS];
        let dot: i64 = st.iter().zip(w).map(|(&s, &w)| i64::from(s) * i64::from(w)).sum();
        let mixed = squash((dot >> 16).clamp(-2047, 2047) as i32);
        // The map interpolates between the two points around the mixed probability.
        let s = (stretch(t, mixed as u32) + 2048) * 32;
        let (lo, wt) = ((s >> 12) as usize, s & 0xfff);
        let row = self.apm_block + node * APM_POINTS + lo;
        let at = |j: usize| i32::from(self.apm[row + j].wrapping_add(APM_START[lo + j]));
        let mapped = (at(0) * (4096 - wt) + at(1) * wt) >> 16;
        let p = ((mixed * (4 - APM_SHARE) + mapped * APM_SHARE + 2) >> 2).clamp(1, (1 << PROB_BITS) - 1);
        Prediction {
            p: p as u32,
            st,
            set,
            mixed,
            apm_at: row + usize::from(wt >= 2048),
            apm_point: lo + usize::from(wt >= 2048),
            o3_at,
            o3,
            word_at,
            word,
        }
    }

    /// Learns `bit` (true for one) after `prediction`.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub(crate) fn update(&mut self, prediction: &Prediction, bit: bool) {
        let mut o3 = prediction.o3;
        crate::rc::update(&mut o3, bit);
        self.o3[prediction.o3_at] = o3;
        let mut word = prediction.word;
        crate::rc::update(&mut word, bit);
        self.words[prediction.word_at] = word;
        let zero = i32::from(!bit);
        let err = (zero << PROB_BITS) - prediction.mixed;
        let w = &mut self.weights[prediction.set * INPUTS..prediction.set * INPUTS + INPUTS];
        for (w, &s) in w.iter_mut().zip(&prediction.st) {
            *w += (s * err) >> LEARNING_SHIFT;
        }
        let target = (zero << 16) + (zero << APM_RATE) - zero - zero;
        let start = APM_START[prediction.apm_point];
        let cell = &mut self.apm[prediction.apm_at];
        let value = i32::from(cell.wrapping_add(start));
        *cell = ((value + ((target - value) >> APM_RATE)) as u16).wrapping_sub(start);
    }
}

impl Cm {
    /// The current context's followers in the byte range of tree node `node`: those in its
    /// lower half and all.
    #[allow(clippy::cast_possible_truncation)]
    fn counts(&mut self, node: usize) -> (u32, u32) {
        let depth = (node as u32).ilog2();
        let width = 256usize >> depth;
        let lo = (node - (1 << depth)) * width;
        if self.followers.len() <= FEW_FOLLOWERS {
            let (mut zeros, mut total) = (0, 0);
            for &f in &self.followers {
                let f = usize::from(f);
                total += u32::from(f >= lo && f < lo + width);
                zeros += u32::from(f >= lo && f < lo + width / 2);
            }
            return (zeros, total);
        }
        let followers = &self.followers;
        let cum = self.cumulative.get_or_insert_with(|| {
            let mut cum = Box::new([0u16; 257]);
            for &f in followers {
                cum[usize::from(f) + 1] += 1;
            }
            for i in 1..257 {
                cum[i] += cum[i - 1];
            }
            cum
        });
        (
            u32::from(cum[lo + width / 2] - cum[lo]),
            u32::from(cum[lo + width] - cum[lo]),
        )
    }
}

/// Followers up to which counting them for each node is cheaper than cumulative counts.
const FEW_FOLLOWERS: usize = 32;

/// A cell's first value from the sample's followers of its context: for the node's range of
/// byte values, `total` followers and `zeros` in the lower half, `(zeros·4096 + p) / (total +
/// 1)` of the lower order's probability `p`; with none, `p`.
#[allow(clippy::cast_possible_truncation)]
fn seed(zeros: u32, total: u32, p: u32) -> Prob {
    if total == 0 {
        return crate::rc::make_prob(p as u16, 0);
    }
    let q = ((zeros << PROB_BITS) + O3_SEED_WEIGHT * p) / (total + O3_SEED_WEIGHT);
    let one = 1u32 << PROB_BITS;
    crate::rc::make_prob(q.clamp(one / 128, one - one / 128) as u16, total.min(O3_SEED_COUNT) as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stretch_inverts_squash() {
        for x in (-1200..1200).step_by(37) {
            let p = squash(x).cast_unsigned();
            assert!((stretch(stretch_table(), p) - x).abs() <= 40, "{x} {p}");
        }
        assert!(squash(0) == 2047 && stretch(stretch_table(), 2047) == 0);
    }
}
