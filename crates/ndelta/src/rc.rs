//! Adaptive binary range coder.
//!
//! Carry-propagating encoder in the style of LZMA. The encoder trims its tail so that a
//! stream costs only the bytes it needs; the decoder treats bytes past the end as zero.

use crate::prelude::*;

pub(crate) const PROB_BITS: u32 = 12;
const PROB_ONE: u32 = 1 << PROB_BITS;
const TOP: u32 = 1 << 24;
const DIRECT_CHUNK: u32 = 16;

/// Probability of a zero bit in the low `PROB_BITS`, stored XOR `HALF` so that zeroed memory
/// starts at one half, and in the top bits how often it has been updated. Young
/// probabilities adapt quickly and settle to a slower rate as they see more bits.
pub(crate) type Prob = u16;
const HALF: u32 = 1 << (PROB_BITS - 1);
const PROB_MASK: u32 = PROB_ONE - 1;
const MAX_COUNT: u32 = 15;

/// Adaptation rate by update count, in units of 1/65536: `1 / (count + 1.5)`, so a young
/// probability tracks the running frequency, settling at 1/16.
#[allow(clippy::cast_possible_truncation)]
const RATES: [u32; 16] = {
    let mut table = [0u32; 16];
    let mut n = 0;
    while n < 16 {
        let twice: u32 = if n * 2 + 3 > 32 { 32 } else { n as u32 * 2 + 3 };
        table[n] = 2 * 65536 / twice;
        n += 1;
    }
    table
};

/// A probability of a zero bit `p` (out of `PROB_ONE`) that has already seen `count` updates.
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn make_prob(p: u16, count: u16) -> Prob {
    (u32::from(p) ^ HALF | (u32::from(count.min(MAX_COUNT as u16)) << PROB_BITS)) as u16
}

/// The probability of a zero bit in `prob`, out of `PROB_ONE`.
#[inline(always)]
pub(crate) fn get(prob: Prob) -> u32 {
    (u32::from(prob) & PROB_MASK) ^ HALF
}

#[inline(always)]
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn update(prob: &mut Prob, bit: bool) {
    let count = u32::from(*prob) >> PROB_BITS;
    let rate = RATES[count as usize];
    let p = get(*prob);
    // The distance to move and the direction are selected by mask, without a branch: data
    // bits are often unpredictable, and a mispredicted branch costs more than the arithmetic.
    let mask = u32::from(bit).wrapping_neg();
    let step = (((p & mask) | ((PROB_ONE - p) & !mask)) * rate) >> 16;
    let p = p.wrapping_add((step ^ mask).wrapping_sub(mask));
    *prob = ((p ^ HALF) | ((count + 1).min(MAX_COUNT) << PROB_BITS)) as u16;
}

/// A probability of a zero bit with 22 bits of precision, stored XOR ½ so that zeroed
/// memory means ½, and an update count in the top 10 bits. It adapts at rate
/// `1/(count + 1.5)` down to `1/FINE_LIMIT`, and is coded with 16 bits, so near-certain bits
/// cost far less than with a [`Prob`] (down to about 0.00002 bits instead of 0.005).
pub(crate) type FineProb = u32;

const FINE_BITS: u32 = 22;
const FINE_HALF: u32 = 1 << (FINE_BITS - 1);
const FINE_MASK: u32 = (1 << FINE_BITS) - 1;
const FINE_LIMIT: u32 = 12;

/// `2^16 / (count + 1.5)`.
const FINE_RATES: [u32; FINE_LIMIT as usize + 1] = {
    let mut rates = [0; FINE_LIMIT as usize + 1];
    let mut i = 0;
    while i <= FINE_LIMIT {
        rates[i as usize] = (2 << 16) / (2 * i + 3);
        i += 1;
    }
    rates
};

/// The settled probabilities of a zero bit, from `FINE_SETTLED` on: rated at the full count,
/// so close to certain that a zero bit leaves them as they are, and coded as `0xffff`.
const FINE_SETTLED: FineProb =
    (FINE_LIMIT << FINE_BITS) | ((FINE_MASK + 1 - FINE_SETTLED_SPAN) ^ FINE_HALF);
const FINE_SETTLED_SPAN: u32 = (1u32 << 16).div_ceil(FINE_RATES[FINE_LIMIT as usize]);

/// The probability of a zero bit, in 16 bits, never 0 or 1.
#[inline(always)]
fn fine_get(prob: FineProb) -> u32 {
    (((prob & FINE_MASK) ^ FINE_HALF) >> (FINE_BITS - 16)).clamp(1, 0xffff)
}

/// [`fine_update`] for a zero bit, in unsigned arithmetic (the step is never negative). At
/// the count's limit (96% of the unsettled change flags of executables) the rate is a
/// constant: no table load on the probability's dependency chain.
#[inline(always)]
fn fine_update_zero(prob: &mut FineProb) {
    let p = (*prob & FINE_MASK) ^ FINE_HALF;
    if *prob >> FINE_BITS >= FINE_LIMIT {
        #[allow(clippy::cast_possible_truncation)]
        let step = ((u64::from(FINE_MASK - p) * u64::from(FINE_RATES[FINE_LIMIT as usize])) >> 16) as u32;
        *prob = ((p + step) ^ FINE_HALF) | (FINE_LIMIT << FINE_BITS);
        return;
    }
    let count = *prob >> FINE_BITS;
    #[allow(clippy::cast_possible_truncation)]
    let step = ((u64::from(FINE_MASK - p) * u64::from(FINE_RATES[count as usize])) >> 16) as u32;
    *prob = ((p + step) ^ FINE_HALF) | ((count + 1).min(FINE_LIMIT) << FINE_BITS);
}

#[inline(always)]
fn fine_update(prob: &mut FineProb, bit: bool) {
    let count = (*prob >> FINE_BITS).min(FINE_LIMIT);
    let p = i64::from((*prob & FINE_MASK) ^ FINE_HALF);
    let target = if bit { 0 } else { i64::from(FINE_MASK) };
    let p = p + (((target - p) * i64::from(FINE_RATES[count as usize])) >> 16);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    {
        *prob = ((p as u32) ^ FINE_HALF) | ((count + 1).min(FINE_LIMIT) << FINE_BITS);
    }
}

#[inline(always)]
pub(crate) fn price(prob: Prob, bit: bool) -> u32 {
    let p = get(prob);
    let p = if bit { PROB_ONE - p } else { p };
    PRICES[(p >> PRICE_SHIFT) as usize]
}

/// [`price`] for a bare probability of a zero bit `p` (1 to `PROB_ONE - 1`).
#[inline(always)]
pub(crate) fn price_of(p: u32, bit: bool) -> u32 {
    let p = if bit { PROB_ONE - p } else { p };
    PRICES[(p >> PRICE_SHIFT) as usize]
}

/// [`price`] for a fine probability.
#[inline]
pub(crate) fn fine_price(prob: FineProb, bit: bool) -> u32 {
    let p = fine_get(prob);
    let p = if bit { 0x1_0000 - p } else { p };
    PRICES[(p >> (16 - PROB_BITS + PRICE_SHIFT)) as usize]
}

pub(crate) const PRICE_FRAC: u32 = 4;
const PRICE_SHIFT: u32 = 2;
const PRICE_ENTRIES: usize = (PROB_ONE >> PRICE_SHIFT) as usize;

/// `PRICES[p]` is `-log2(p / PRICE_ENTRIES)` in units of `1 / 2^PRICE_FRAC` bits.
static PRICES: [u32; PRICE_ENTRIES] = build_prices();

const fn build_prices() -> [u32; PRICE_ENTRIES] {
    let mut table = [0u32; PRICE_ENTRIES];
    let mut i = 1;
    while i < PRICE_ENTRIES {
        table[i] = neg_log2_fixed(i as u64, PRICE_ENTRIES as u64);
        i += 1;
    }
    table[0] = table[1] + (1 << PRICE_FRAC);
    table
}

/// `log2(x)` (`x` at least 1) with `PRICE_FRAC` fractional bits, from the top bits below the
/// leading one.
#[inline]
pub(crate) fn log2_fixed(x: u32) -> u32 {
    let e = x.ilog2();
    (e << PRICE_FRAC) + u32::from(LOG2_FRAC[((x << (31 - e)) >> (31 - LOG2_FRAC_BITS)) as usize & ((1 << LOG2_FRAC_BITS) - 1)])
}

const LOG2_FRAC_BITS: u32 = 6;
/// `log2(1 + i / 64)` with `PRICE_FRAC` fractional bits.
#[allow(clippy::cast_possible_truncation)]
static LOG2_FRAC: [u8; 1 << LOG2_FRAC_BITS] = {
    let mut t = [0u8; 1 << LOG2_FRAC_BITS];
    let mut i = 0;
    while i < t.len() {
        t[i] = ((1 << PRICE_FRAC) - neg_log2_fixed((64 + i) as u64, 128)) as u8;
        i += 1;
    }
    t
};

/// `-log2(num / den)` with `PRICE_FRAC` fractional bits; `den` must be a power of two.
const fn neg_log2_fixed(num: u64, den: u64) -> u32 {
    let exp = num.ilog2();
    let mut mantissa = (num as u128) << (32 - exp);
    let mut log = exp << PRICE_FRAC;
    let mut bit = PRICE_FRAC;
    while bit > 0 {
        bit -= 1;
        mantissa = (mantissa * mantissa) >> 32;
        if mantissa >= 2 << 32 {
            mantissa >>= 1;
            log += 1 << bit;
        }
    }
    (den.ilog2() << PRICE_FRAC) - log
}

/// Zero bytes the encoder may leave off the end of a stream and the decoder reads in their
/// place before it calls the stream damaged.
const PADDING: usize = 8;

#[derive(Debug)]
pub(crate) struct Encoder {
    low: u64,
    range: u32,
    cache: u8,
    cache_size: u64,
    out: Vec<u8>,
}

impl Encoder {
    pub(crate) fn new(out: Vec<u8>) -> Self {
        Self {
            low: 0,
            range: u32::MAX,
            cache: 0,
            cache_size: 1,
            out,
        }
    }

    #[inline(always)]
    pub(crate) fn fine_bit(&mut self, prob: &mut FineProb, bit: bool) {
        let bound = (self.range >> 16) * fine_get(*prob);
        if bit {
            self.low += u64::from(bound);
            self.range -= bound;
        } else {
            self.range = bound;
        }
        fine_update(prob, bit);
        while self.range < TOP {
            self.range <<= 8;
            self.shift_low();
        }
    }

    /// Codes `bit` with a probability of a zero `p` (1 to `PROB_ONE - 1`) that adapts
    /// elsewhere.
    #[inline(always)]
    pub(crate) fn bit_at(&mut self, p: u32, bit: bool) {
        let bound = (self.range >> PROB_BITS) * p;
        if bit {
            self.low += u64::from(bound);
            self.range -= bound;
        } else {
            self.range = bound;
        }
        while self.range < TOP {
            self.range <<= 8;
            self.shift_low();
        }
    }

    #[inline(always)]
    pub(crate) fn bit(&mut self, prob: &mut Prob, bit: bool) {
        #[cfg(ndelta_research)]
        cost::add(-crate::math::log2(f64::from(if bit { PROB_ONE - get(*prob) } else { get(*prob) }) / f64::from(PROB_ONE)));
        let bound = (self.range >> PROB_BITS) * get(*prob);
        if bit {
            self.low += u64::from(bound);
            self.range -= bound;
        } else {
            self.range = bound;
        }
        update(prob, bit);
        while self.range < TOP {
            self.range <<= 8;
            self.shift_low();
        }
    }

    /// Codes a zero bit with each of `contexts`' probabilities in `probs`, in order, as
    /// [`Encoder::fine_bit`] would: the range stays in a register, and a probability used
    /// again right away is not stored and loaded back in between (unchanged runs of
    /// approximate copies repeat the same context for long stretches). A settled
    /// probability's zero leaves it as it is and takes `range >> 16` (256 to 65535) down by
    /// exactly one, the range becoming `(range >> 16) * 0xffff`: such zeros are counted and
    /// the range set once for them, while no renormalization is due.
    #[inline]
    pub(crate) fn fine_zeros(
        &mut self,
        probs: &mut [FineProb],
        contexts: impl Iterator<Item = usize>,
    ) {
        let mut range = self.range;
        // Settled zeros not yet taken off the range, and how many it can take.
        let (mut zeros, mut room) = (0, (range >> 16) - 256);
        for c in contexts {
            let prob = &mut probs[c];
            let settled = prob.wrapping_sub(FINE_SETTLED) < FINE_SETTLED_SPAN;
            if settled && zeros < room {
                zeros += 1;
                continue;
            }
            if zeros > 0 {
                range = ((range >> 16) + 1 - zeros) * 0xffff;
                zeros = 0;
            }
            range = (range >> 16) * fine_get(*prob);
            fine_update_zero(prob);
            if range < TOP {
                self.range = range;
                while self.range < TOP {
                    self.range <<= 8;
                    self.shift_low();
                }
                range = self.range;
            }
            room = (range >> 16) - 256;
        }
        if zeros > 0 {
            range = ((range >> 16) + 1 - zeros) * 0xffff;
        }
        self.range = range;
    }

    /// Codes `bit` with a fixed probability `zero` (of a zero bit, in 16 bits, 1 to 65535).
    #[inline(always)]
    pub(crate) fn static_bit(&mut self, zero: u32, bit: bool) {
        let bound = (self.range >> 16) * zero;
        if bit {
            self.low += u64::from(bound);
            self.range -= bound;
        } else {
            self.range = bound;
        }
        while self.range < TOP {
            self.range <<= 8;
            self.shift_low();
        }
    }

    /// Codes the symbol whose frequency is `freq` of `total` (at most `1 << 16`), after
    /// symbols of `cum` in all.
    pub(crate) fn frequency(&mut self, cum: u32, freq: u32, total: u32) {
        #[cfg(ndelta_research)]
        cost::add(f64::from(total).log2() - f64::from(freq).log2());
        let r = self.range / total;
        self.low += u64::from(r * cum);
        self.range = r * freq;
        while self.range < TOP {
            self.range <<= 8;
            self.shift_low();
        }
    }

    /// Codes `value` below `n` in about `log2(n)` bits (a truncated binary code).
    pub(crate) fn uniform(&mut self, value: u64, n: u64) {
        if n <= 1 {
            return;
        }
        let k = n.ilog2();
        let short = (2u64 << k) - n;
        if value < short {
            self.direct(value, k);
        } else {
            // Read back as `k` bits and then one, so written the same way.
            self.direct(value.midpoint(short), k);
            self.direct((value + short) & 1, 1);
        }
    }

    /// Writes the low `count` bits of `value`, most significant first, at probability 1/2.
    pub(crate) fn direct(&mut self, value: u64, count: u32) {
        #[cfg(ndelta_research)]
        cost::add(f64::from(count));
        let mut left = count;
        while left > 0 {
            let take = left.min(DIRECT_CHUNK);
            left -= take;
            let chunk = (value >> left) & ((1 << take) - 1);
            self.range >>= take;
            self.low += u64::from(self.range) * chunk;
            while self.range < TOP {
                self.range <<= 8;
                self.shift_low();
            }
        }
    }

    #[allow(clippy::cast_possible_truncation)]
    fn shift_low(&mut self) {
        if self.low < 0xFF00_0000 || self.low >= 1 << 32 {
            let carry = (self.low >> 32) as u8;
            let mut byte = self.cache;
            loop {
                #[allow(clippy::disallowed_methods)] // encoder: the coded bytes, fewer than the symbols coded (out of memory only where those fit)
                self.out.push(byte.wrapping_add(carry));
                byte = 0xFF;
                self.cache_size -= 1;
                if self.cache_size == 0 {
                    break;
                }
            }
            self.cache = (self.low >> 24) as u8;
        }
        self.cache_size += 1;
        self.low = (self.low & 0x00FF_FFFF) << 8;
    }

    /// Research: information coded so far in bits (differences are exact).
    #[cfg(ndelta_research)]
    #[allow(clippy::cast_precision_loss)]
    pub(crate) fn bits(&self) -> f64 {
        (self.out.len() as f64 + self.cache_size as f64) * 8.0 - crate::math::log2(f64::from(self.range))
    }

    /// Bytes written so far, including what the stream started with.
    pub(crate) fn len(&self) -> usize {
        self.out.len()
    }

    /// Ends the stream, choosing the final value with the most trailing zero bytes.
    pub(crate) fn finish(mut self, start: usize) -> Vec<u8> {
        let high = self.low + u64::from(self.range);
        for shift in [32u32, 24, 16, 8, 0] {
            let mask = (1u64 << shift) - 1;
            let value = (self.low + mask) & !mask;
            if value < high {
                self.low = value;
                break;
            }
        }
        for _ in 0..5 {
            self.shift_low();
        }
        let mut out = self.out;
        // The first byte the encoder emits is the empty initial cache, always zero.
        debug_assert_eq!(out.get(start), Some(&0));
        out.remove(start);
        // The decoder reads every byte written here and zeros past the end, but takes reading
        // more than PADDING of them for a damaged stream: a stream that ends in a long run of
        // zero bytes (a long tail coded at near-certain odds) keeps the rest of the run.
        let mut dropped = 0;
        while dropped < PADDING && out.len() > start && out.last() == Some(&0) {
            out.pop();
            dropped += 1;
        }
        out
    }
}

#[derive(Debug)]
pub(crate) struct Decoder<'a> {
    data: &'a [u8],
    pos: usize,
    range: u32,
    code: u32,
}

impl<'a> Decoder<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        let mut dec = Self {
            data,
            pos: 0,
            range: u32::MAX,
            code: 0,
        };
        for _ in 0..4 {
            dec.code = (dec.code << 8) | u32::from(dec.next_byte());
        }
        dec
    }

    #[inline(always)]
    fn next_byte(&mut self) -> u8 {
        let byte = self.data.get(self.pos).copied().unwrap_or(0);
        self.pos += 1;
        byte
    }

    #[inline(always)]
    pub(crate) fn fine_bit(&mut self, prob: &mut FineProb) -> bool {
        let bound = (self.range >> 16) * fine_get(*prob);
        let bit = self.code >= bound;
        let mask = u32::from(bit).wrapping_neg();
        self.code -= bound & mask;
        self.range = ((self.range - bound) & mask) | (bound & !mask);
        fine_update(prob, bit);
        while self.range < TOP {
            self.range <<= 8;
            self.code = (self.code << 8) | u32::from(self.next_byte());
        }
        bit
    }

    /// [`Decoder::fine_bit`] down the bit tree `tree` from node 1, `levels` deep: the node
    /// reached (`1 << levels` and up). Both children's probabilities are loaded and turned
    /// into odds before the bit that chooses between them is known, and the coder's state
    /// stays in registers.
    #[inline(always)]
    pub(crate) fn fine_tree<const N: usize>(&mut self, tree: &mut [FineProb; N], levels: u32) -> usize {
        let (data, mut pos, mut range, mut code) = (self.data, self.pos, self.range, self.code);
        let mut node = 1;
        let mut prob = tree[node & (N - 1)];
        let mut p = fine_get(prob);
        for _ in 0..levels {
            let k = 2 * node;
            let children = [tree[k & (N - 1)], tree[(k + 1) & (N - 1)]];
            let odds = [fine_get(children[0]), fine_get(children[1])];
            let bound = (range >> 16) * p;
            let bit = code >= bound;
            let mask = u32::from(bit).wrapping_neg();
            code -= bound & mask;
            range = ((range - bound) & mask) | (bound & !mask);
            fine_update(&mut prob, bit);
            tree[node & (N - 1)] = prob;
            while range < TOP {
                range <<= 8;
                code = (code << 8) | u32::from(data.get(pos).copied().unwrap_or(0));
                pos += 1;
            }
            node = k | usize::from(bit);
            prob = children[usize::from(bit)];
            p = odds[usize::from(bit)];
        }
        (self.pos, self.range, self.code) = (pos, range, code);
        node
    }

    /// As [`Decoder::fine_bit`], for bits that are nearly always zero: there a branch is
    /// predicted well and costs less than selecting both outcomes by mask.
    #[inline(always)]
    pub(crate) fn fine_bit_rare(&mut self, prob: &mut FineProb) -> bool {
        let bound = (self.range >> 16) * fine_get(*prob);
        let bit = self.code >= bound;
        if bit {
            self.code -= bound;
            self.range -= bound;
        } else {
            self.range = bound;
        }
        // A probability that has settled stays as it is: not storing it again spares the
        // next use of it the wait for the store.
        let mut updated = *prob;
        fine_update(&mut updated, bit);
        if updated != *prob {
            *prob = updated;
        }
        while self.range < TOP {
            self.range <<= 8;
            self.code = (self.code << 8) | u32::from(self.next_byte());
        }
        bit
    }

    /// [`Decoder::fine_bit_rare`] over positions `from..to`, with the probability of each in
    /// `probs` at `context(position)`, while the bits are zero: the position of the first one
    /// bit, if any. The coder's state stays in registers, and a probability that has settled
    /// near certainty needs neither its precise value nor an update.
    #[inline(always)]
    pub(crate) fn fine_until_one(
        &mut self,
        probs: &mut [FineProb],
        (from, to): (usize, usize),
        mut context: impl FnMut(usize) -> usize,
    ) -> Option<usize> {
        let (data, mut pos, mut range, mut code) = (self.data, self.pos, self.range, self.code);
        for k in from..to {
            let prob = &mut probs[context(k)];
            let p = *prob;
            let settled = p.wrapping_sub(FINE_SETTLED) < FINE_SETTLED_SPAN;
            let bound = (range >> 16) * if settled { 0xffff } else { fine_get(p) };
            if code >= bound {
                // The one bit: the loop is left here (a flag tested every step cost more).
                code -= bound;
                range -= bound;
                fine_update(prob, true);
                while range < TOP {
                    range <<= 8;
                    code = (code << 8) | u32::from(data.get(pos).copied().unwrap_or(0));
                    pos += 1;
                }
                (self.pos, self.range, self.code) = (pos, range, code);
                return Some(k);
            }
            range = bound;
            #[cfg(ndelta_knobs)]
            if crate::tune::get("DSTAT", 0) == 1 {
                let c = if settled { &crate::tune::work::FLAGS_SETTLED } else { &crate::tune::work::FLAGS_UNSETTLED };
                c.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            }
            if !settled {
                fine_update_zero(prob);
            }
            while range < TOP {
                range <<= 8;
                code = (code << 8) | u32::from(data.get(pos).copied().unwrap_or(0));
                pos += 1;
            }
        }
        (self.pos, self.range, self.code) = (pos, range, code);
        None
    }

    /// [`Decoder::fine_until_one`] over the positions whose contexts are `contexts`, in order:
    /// the index in it of the first one bit, if any. A loop of its own: the contexts walked as a
    /// slice rather than asked of a closure per position (the flags of approximate copies' unchanged
    /// bytes, a third of a level 3 executable's decode).
    pub(crate) fn fine_until_one_in(&mut self, probs: &mut [FineProb], contexts: &[u16]) -> Option<usize> {
        let (data, mut pos, mut range, mut code) = (self.data, self.pos, self.range, self.code);
        for (k, &context) in contexts.iter().enumerate() {
            let prob = &mut probs[usize::from(context)];
            let p = *prob;
            let settled = p.wrapping_sub(FINE_SETTLED) < FINE_SETTLED_SPAN;
            let bound = (range >> 16) * if settled { 0xffff } else { fine_get(p) };
            if code >= bound {
                code -= bound;
                range -= bound;
                fine_update(prob, true);
                while range < TOP {
                    range <<= 8;
                    code = (code << 8) | u32::from(data.get(pos).copied().unwrap_or(0));
                    pos += 1;
                }
                (self.pos, self.range, self.code) = (pos, range, code);
                return Some(k);
            }
            range = bound;
            #[cfg(ndelta_knobs)]
            if crate::tune::get("DSTAT", 0) == 1 {
                let c = if settled { &crate::tune::work::FLAGS_SETTLED } else { &crate::tune::work::FLAGS_UNSETTLED };
                c.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            }
            if !settled {
                fine_update_zero(prob);
            }
            while range < TOP {
                range <<= 8;
                code = (code << 8) | u32::from(data.get(pos).copied().unwrap_or(0));
                pos += 1;
            }
        }
        (self.pos, self.range, self.code) = (pos, range, code);
        None
    }

    /// [`Decoder::bit`] on a probability already loaded: the bit and the updated probability.
    #[inline(always)]
    pub(crate) fn bit_of(&mut self, prob: Prob) -> (bool, Prob) {
        let mut prob = prob;
        let bit = self.bit(&mut prob);
        (bit, prob)
    }

    /// Decodes a bit coded by [`Encoder::bit_at`].
    #[inline(always)]
    pub(crate) fn bit_at(&mut self, p: u32) -> bool {
        let bound = (self.range >> PROB_BITS) * p;
        let bit = self.code >= bound;
        let mask = u32::from(bit).wrapping_neg();
        self.code -= bound & mask;
        self.range = ((self.range - bound) & mask) | (bound & !mask);
        while self.range < TOP {
            self.range <<= 8;
            self.code = (self.code << 8) | u32::from(self.next_byte());
        }
        bit
    }

    #[inline(always)]
    pub(crate) fn bit(&mut self, prob: &mut Prob) -> bool {
        let bound = (self.range >> PROB_BITS) * get(*prob);
        let bit = self.code >= bound;
        let mask = u32::from(bit).wrapping_neg();
        self.code -= bound & mask;
        self.range = ((self.range - bound) & mask) | (bound & !mask);
        update(prob, bit);
        while self.range < TOP {
            self.range <<= 8;
            self.code = (self.code << 8) | u32::from(self.next_byte());
        }
        bit
    }

    /// A bit coded with [`Encoder::static_bit`]; zeros are expected to be common.
    #[inline(always)]
    pub(crate) fn static_bit(&mut self, zero: u32) -> bool {
        let bound = (self.range >> 16) * zero;
        let bit = self.code >= bound;
        if bit {
            self.code -= bound;
            self.range -= bound;
        } else {
            self.range = bound;
        }
        while self.range < TOP {
            self.range <<= 8;
            self.code = (self.code << 8) | u32::from(self.next_byte());
        }
        bit
    }

    /// The start of a symbol coded with [`Encoder::frequency`] of `total`: the scale for
    /// [`Decoder::take`] and where in `0..total` the symbol is.
    pub(crate) fn frequency(&mut self, total: u32) -> (u32, u32) {
        let r = self.range / total;
        (r, (self.code / r).min(total - 1))
    }

    /// Takes the symbol [`Decoder::frequency`] found, at `cum` with frequency `freq`.
    pub(crate) fn take(&mut self, r: u32, cum: u32, freq: u32) {
        self.code -= r * cum;
        self.range = r * freq;
        while self.range < TOP {
            self.range <<= 8;
            self.code = (self.code << 8) | u32::from(self.next_byte());
        }
    }

    /// A value coded with [`Encoder::uniform`]; at most `n - 1` for any input.
    pub(crate) fn uniform(&mut self, n: u64) -> u64 {
        if n <= 1 {
            return 0;
        }
        let k = n.ilog2();
        let short = (2u64 << k) - n;
        let x = self.direct(k);
        if x < short {
            x
        } else {
            (((x << 1) | self.direct(1)) - short).min(n - 1)
        }
    }

    pub(crate) fn direct(&mut self, count: u32) -> u64 {
        let mut value = 0u64;
        let mut left = count;
        while left > 0 {
            let take = left.min(DIRECT_CHUNK);
            left -= take;
            self.range >>= take;
            // A bit or two by comparison: the division costs more (lengths of copies send one
            // or two raw bits).
            let chunk = match take {
                1 => u32::from(self.code >= self.range),
                2 => {
                    u32::from(self.code >= self.range)
                        + u32::from(self.code >= 2 * self.range)
                        + u32::from(self.code >= 3 * self.range)
                }
                _ => (self.code / self.range).min((1 << take) - 1),
            };
            self.code -= chunk * self.range;
            value = (value << take) | u64::from(chunk);
            while self.range < TOP {
                self.range <<= 8;
                self.code = (self.code << 8) | u32::from(self.next_byte());
            }
        }
        value
    }

    /// Whether the stream, its last symbol decoded, ends exactly as [`Encoder::finish`] ends one:
    /// the decoder reads as many bytes as the encoder wrote before trimming, so the bytes it read
    /// past the end are the zeros trimmed (at most `PADDING`, all of the trailing zeros unless
    /// that many); and the last four bytes it read are the final value `finish` picks, the one in
    /// the interval with the most trailing zero bytes (the interval's low end is that value less
    /// the code). Nothing else is the end of a stream: other bytes there are corrupt.
    pub(crate) fn ended(&self) -> bool {
        let Some(trimmed) = self.pos.checked_sub(self.data.len()) else { return false };
        if trimmed > PADDING || (trimmed < PADDING && self.data.last() == Some(&0)) {
            return false;
        }
        let byte = |k: usize| u32::from(self.pos.checked_sub(k).and_then(|i| self.data.get(i)).copied().unwrap_or(0));
        let value = byte(4) << 24 | byte(3) << 16 | byte(2) << 8 | byte(1);
        let low = u64::from(value.wrapping_sub(self.code));
        let high = low + u64::from(self.range);
        [32u32, 24, 16, 8, 0]
            .into_iter()
            .map(|shift| (low + (1 << shift) - 1) & !((1 << shift) - 1))
            .find(|&v| v < high)
            .is_some_and(|v| v & u64::from(u32::MAX) == u64::from(value))
    }

    /// True once the decoder has consumed more padding than any valid stream needs.
    pub(crate) fn overrun(&self) -> bool {
        self.pos > self.data.len() + PADDING
    }

    #[cfg(kani)]
    pub(crate) fn kani_state(&self) -> (usize, u32, u32) {
        (self.pos, self.range, self.code)
    }

    #[cfg(kani)]
    pub(crate) fn kani_from_parts(data: &'a [u8], pos: usize, range: u32, code: u32) -> Self {
        Self { data, pos, range, code }
    }
}

#[cfg(kani)]
pub(crate) mod kani_access {
    pub(crate) const FINE_BITS: u32 = super::FINE_BITS;
    pub(crate) const FINE_LIMIT: u32 = super::FINE_LIMIT;
    pub(crate) const FINE_MASK: u32 = super::FINE_MASK;
    pub(crate) const MAX_COUNT: u32 = super::MAX_COUNT;
    pub(crate) const PADDING: usize = super::PADDING;
    pub(crate) const PROB_ONE: u32 = super::PROB_ONE;
    pub(crate) const TOP: u32 = super::TOP;

    pub(crate) fn fine_get(prob: super::FineProb) -> u32 {
        super::fine_get(prob)
    }

    pub(crate) fn fine_update(prob: &mut super::FineProb, bit: bool) {
        super::fine_update(prob, bit);
    }

    pub(crate) fn fine_update_zero(prob: &mut super::FineProb) {
        super::fine_update_zero(prob);
    }
}

/// Cost in bits of coding `bit` with `prob`, for research statistics.
#[cfg(ndelta_research)]
pub(crate) fn fine_cost(prob: FineProb, bit: bool) -> f64 {
    let p0 = f64::from(fine_get(prob)) / 65536.0;
    -crate::math::log2(if bit { 1.0 - p0 } else { p0 })
}

/// Research: coded bits by category ([`cat`]), from the encoder's probabilities.
#[cfg(ndelta_research)]
pub(crate) mod cost {
    use core::cell::{Cell, RefCell};

    std::thread_local! {
        static CAT: Cell<usize> = const { Cell::new(0) };
        static BITS: RefCell<[f64; 8]> = const { RefCell::new([0.0; 8]) };
    }

    pub(crate) fn add(bits: f64) {
        let c = CAT.with(Cell::get);
        BITS.with(|b| b.borrow_mut()[c] += bits);
    }

    pub(crate) fn set(c: usize) {
        CAT.with(|x| x.set(c));
    }

    /// Bits per category since the last call: copy flags, source flags, distances, lengths,
    /// literals, other.
    #[must_use]
    pub(crate) fn take() -> [f64; 8] {
        BITS.with(|b| core::mem::take(&mut *b.borrow_mut()))
    }
}

/// Research: the category the next coded bits count in.
#[inline(always)]
#[allow(unused_variables)]
pub(crate) fn cost_cat(c: usize) {
    #[cfg(ndelta_research)]
    cost::set(c);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The end check fixes every byte of a stream for the bits it decodes (review 5, row 4, said
    /// it proved nothing once 4 or more bytes are read past the end): one byte of an encoder's
    /// stream changed so that every decision stays as it was is refused, for every byte and
    /// several changes of it. (A stream that decodes other operations to the same data is a
    /// different coding, not a different end.)
    #[test]
    fn a_value_outside_the_interval_is_refused_at_the_end() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let (mut same, mut streams) = (0, 0);
        for _ in 0..400 {
            let count = 40 + usize::try_from(next() % 400).unwrap_or(0);
            let prob = 1 + u32::try_from(next() % u64::from(PROB_ONE - 1)).unwrap_or(0);
            let bits: Vec<bool> = (0..count).map(|_| next() % u64::from(PROB_ONE) >= u64::from(prob)).collect();
            let mut enc = Encoder::new(Vec::new());
            for &bit in &bits {
                enc.bit_at(prob, bit);
            }
            let stream = enc.finish(0);
            let decode = |data: &[u8]| {
                let mut dec = Decoder::new(data);
                let got: Vec<bool> = (0..count).map(|_| dec.bit_at(prob)).collect();
                (got, dec.ended())
            };
            assert_eq!(decode(&stream), (bits.clone(), true));
            streams += 1;
            for j in 0..stream.len() {
                for delta in [1u8, 2, 0x10, 0x80] {
                    let mut other = stream.clone();
                    other[j] = other[j].wrapping_add(delta);
                    let (got, ended) = decode(&other);
                    if got == bits {
                        same += 1;
                        assert!(!ended, "byte {j} + {delta} of {stream:x?} passed");
                    }
                }
            }
        }
        assert!(streams == 400 && same > 0, "{same}");
    }

    #[test]
    fn settled_fine_probabilities_are_exactly_those_a_zero_leaves() {
        for count in 0..=FINE_LIMIT {
            for low in 0..=FINE_MASK {
                let p = count << FINE_BITS | low;
                let mut updated = p;
                fine_update(&mut updated, false);
                let settled = p.wrapping_sub(FINE_SETTLED) < FINE_SETTLED_SPAN;
                assert_eq!(settled, updated == p, "{p:#x}");
                let mut zero = p;
                fine_update_zero(&mut zero);
                assert_eq!(zero, updated);
                assert!(!settled || fine_get(p) == 0xffff);
            }
        }
    }

    #[test]
    fn static_bits_and_uniform_values_roundtrip() {
        let mut state = 0x1234_5678_9abc_def1u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut items = Vec::new();
        for _ in 0..100_000 {
            let r = next();
            if r % 3 == 0 {
                let n = 1 + next() % 1000;
                items.push((true, next() % n, n));
            } else {
                let p = 1 + (next() % 65535);
                items.push((false, u64::from(next() % 65536 >= p), p));
            }
        }
        let mut enc = Encoder::new(Vec::new());
        for &(uniform, v, n) in &items {
            if uniform {
                enc.uniform(v, n);
            } else {
                #[allow(clippy::cast_possible_truncation)]
                enc.static_bit(n as u32, v == 1);
            }
        }
        let out = enc.finish(0);
        let mut dec = Decoder::new(&out);
        for (i, &(uniform, v, n)) in items.iter().enumerate() {
            let got = if uniform {
                dec.uniform(n)
            } else {
                #[allow(clippy::cast_possible_truncation)]
                u64::from(dec.static_bit(n as u32))
            };
            assert_eq!(got, v, "item {i}");
        }
    }

    #[test]
    fn long_zero_tail_is_not_an_overrun() {
        // Values of zero code as zero bytes: 100 of them at the end leave a run of zeros that
        // the encoder must not drop beyond what the decoder accepts (macho-x64/etcd at -4).
        let mut enc = Encoder::new(Vec::new());
        for v in [7, 200, 13] {
            enc.uniform(v, 256);
        }
        for _ in 0..100 {
            enc.uniform(0, 256);
        }
        let out = enc.finish(0);
        let mut dec = Decoder::new(&out);
        for v in [7, 200, 13] {
            assert_eq!(dec.uniform(256), v);
        }
        for i in 0..100 {
            assert_eq!(dec.uniform(256), 0, "zero {i}");
            assert!(!dec.overrun(), "overrun at zero {i} of 100, stream {} bytes", out.len());
        }
    }

    #[test]
    fn roundtrip_fine_bits_mixed_with_coarse() {
        let mut state = 0x0bad_cafe_dead_beefu64;
        let mut bits = Vec::new();
        for i in 0..200_000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let p = match i / 20_000 % 3 {
                0 => 1,
                1 => 500,
                _ => 9_990,
            };
            bits.push((state % 10_000) < p);
        }
        let mut fine = [0; 3];
        let mut coarse = [0; 2];
        let mut enc = Encoder::new(Vec::new());
        for (i, &b) in bits.iter().enumerate() {
            if i % 5 == 0 {
                enc.bit(&mut coarse[i % 2], b);
            } else {
                enc.fine_bit(&mut fine[i % 3], b);
            }
        }
        let out = enc.finish(0);
        let mut fine = [0; 3];
        let mut coarse = [0; 2];
        let mut dec = Decoder::new(&out);
        for (i, &b) in bits.iter().enumerate() {
            let got = if i % 5 == 0 {
                dec.bit(&mut coarse[i % 2])
            } else {
                dec.fine_bit(&mut fine[i % 3])
            };
            assert_eq!(got, b, "bit {i}");
        }
    }

    #[test]
    fn fine_trees_decode_as_bit_by_bit() {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut values = Vec::new();
        for i in 0..20_000u64 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            // Skewed values, so that the trees' probabilities move apart and settle.
            let v = usize::from(state.to_le_bytes()[0]);
            values.push(if i % 3 == 0 { v } else { (v & 0x7) << (i % 5) & 0xff });
        }
        let mut tree = [0; 256];
        let mut small = [0; 16];
        let mut enc = Encoder::new(Vec::new());
        for &v in &values {
            for (t, bits, v) in [(&mut tree[..], 8, v), (&mut small[..], 4, v & 0xf)] {
                let mut node = 1;
                for i in (0..bits).rev() {
                    let bit = (v >> i) & 1;
                    enc.fine_bit(&mut t[node], bit != 0);
                    node = (node << 1) | bit;
                }
            }
        }
        let out = enc.finish(0);
        let (mut tree, mut small) = ([0; 256], [0; 16]);
        let (mut serial, mut serial_small) = ([0; 256], [0; 16]);
        let mut dec = Decoder::new(&out);
        let mut check = Decoder::new(&out);
        for &v in &values {
            assert_eq!(dec.fine_tree(&mut tree, 8), 0x100 | v);
            assert_eq!(dec.fine_tree(&mut small, 4), 0x10 | (v & 0xf));
            for (t, bits) in [(&mut serial[..], 8), (&mut serial_small[..], 4)] {
                let mut node = 1;
                for _ in 0..bits {
                    node = (node << 1) | usize::from(check.fine_bit(&mut t[node]));
                }
            }
            assert_eq!((tree, small), (serial, serial_small));
            assert_eq!((dec.pos, dec.range, dec.code), (check.pos, check.range, check.code));
        }
    }

    #[test]
    fn fine_zeros_code_as_bit_by_bit() {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let (mut probs, mut serial) = ([0; 5], [0; 5]);
        let (mut enc, mut check) = (Encoder::new(Vec::new()), Encoder::new(Vec::new()));
        for i in 0..3000 {
            let n = (next() % 2000) as usize;
            let contexts: Vec<usize> = (0..n).map(|j| (i + j / 9 + (next() & 1) as usize) % 5).collect();
            enc.fine_zeros(&mut probs, contexts.iter().copied());
            for &c in &contexts {
                check.fine_bit(&mut serial[c], false);
            }
            let (c, bit) = ((next() % 5) as usize, next() % 4 == 0);
            enc.fine_bit(&mut probs[c], bit);
            check.fine_bit(&mut serial[c], bit);
            assert_eq!((probs, enc.range), (serial, check.range));
        }
        assert_eq!(enc.finish(0), check.finish(0));
    }

    #[test]
    fn fine_probabilities_get_confident() {
        let mut prob = 0;
        for _ in 0..100_000 {
            fine_update(&mut prob, false);
        }
        assert!(fine_get(prob) >= 0xfff0);
        for _ in 0..100_000 {
            fine_update(&mut prob, true);
        }
        assert!(fine_get(prob) <= 0x10);
    }

    #[test]
    fn prices_are_monotonic() {
        assert!(PRICES.windows(2).all(|w| w[0] >= w[1]));
        assert_eq!(PRICES[PRICE_ENTRIES / 2], 1 << PRICE_FRAC);
        assert_eq!(PRICES[PRICE_ENTRIES / 4], 2 << PRICE_FRAC);
    }

    #[test]
    fn log2_within_a_step() {
        for x in [1u32, 2, 3, 5, 255, 256, 4095, 65_536, 1_000_001, u32::MAX] {
            let exact = f64::from(x).log2() * f64::from(1 << PRICE_FRAC);
            assert!((f64::from(log2_fixed(x)) - exact).abs() <= 1.0, "{x}");
        }
    }

    #[test]
    fn roundtrip_bits() {
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut bits = Vec::new();
        for i in 0..100_000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            bits.push((state % 100) < if i % 1000 < 500 { 3 } else { 60 });
        }
        let mut probs = [0; 4];
        let mut enc = Encoder::new(vec![9, 9]);
        for (i, &b) in bits.iter().enumerate() {
            enc.bit(&mut probs[i % 4], b);
            if i % 97 == 0 {
                enc.direct(i as u64, 17);
            }
        }
        let out = enc.finish(2);
        assert_eq!(&out[..2], &[9, 9]);
        let mut probs = [0; 4];
        let mut dec = Decoder::new(&out[2..]);
        for (i, &b) in bits.iter().enumerate() {
            assert_eq!(dec.bit(&mut probs[i % 4]), b);
            if i % 97 == 0 {
                assert_eq!(dec.direct(17), i as u64 & 0x1_ffff);
            }
        }
    }

    #[test]
    fn direct_bits_mixed_with_modeled() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut ops = Vec::new();
        for _ in 0..200_000 {
            let r = next();
            if r % 3 == 0 {
                let count = u32::try_from((r >> 8) % 41).unwrap_or(0);
                let value = next() & ((1u64 << count) - 1);
                ops.push((true, count, value));
            } else {
                let skewed = (r >> 30) % 64 != 0;
                let lane = u32::try_from((r >> 8) % 4).unwrap_or(0);
                ops.push((false, lane, u64::from(!skewed && (r >> 20) & 1 == 1)));
            }
        }
        let mut probs = [0; 4];
        let mut enc = Encoder::new(Vec::new());
        for &(direct, a, v) in &ops {
            if direct {
                enc.direct(v, a);
            } else {
                enc.bit(&mut probs[a as usize], v == 1);
            }
        }
        let out = enc.finish(0);
        let mut probs = [0; 4];
        let mut dec = Decoder::new(&out);
        for (i, &(direct, a, v)) in ops.iter().enumerate() {
            if direct {
                assert_eq!(dec.direct(a), v, "op {i}");
            } else {
                assert_eq!(dec.bit(&mut probs[a as usize]), v == 1, "op {i}");
            }
        }
    }

    #[test]
    fn tiny_streams_are_tiny() {
        let enc = Encoder::new(Vec::new());
        assert_eq!(enc.finish(0), Vec::<u8>::new());
        let mut enc = Encoder::new(Vec::new());
        let mut p = 0;
        enc.bit(&mut p, false);
        let out = enc.finish(0);
        assert!(out.len() <= 1);
        let mut p = 0;
        assert!(!Decoder::new(&out).bit(&mut p));
    }
}

