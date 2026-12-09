//! The range encoder and bit prices, as liblzma has them.

use alloc::vec::Vec;

/// Bits of precision of a probability.
const BIT_MODEL_TOTAL_BITS: u32 = 11;
const BIT_MODEL_TOTAL: u32 = 1 << BIT_MODEL_TOTAL_BITS;
const MOVE_BITS: u32 = 5;
const TOP: u32 = 1 << 24;
/// Prices are in 1/16 bits.
pub(crate) const PRICE_SHIFT_BITS: u32 = 4;
const MOVE_REDUCING_BITS: u32 = 4;
/// A price larger than any real one.
pub(crate) const INFINITY_PRICE: u32 = 1 << 30;

/// The price of a bit whose probability (of 0) is `prob`, by its top 7 bits: what liblzma's
/// generator computes (log2 by repeated squaring).
static PRICES: [u32; (BIT_MODEL_TOTAL >> MOVE_REDUCING_BITS) as usize] = prices();

const fn prices() -> [u32; (BIT_MODEL_TOTAL >> MOVE_REDUCING_BITS) as usize] {
    let mut table = [0u32; (BIT_MODEL_TOTAL >> MOVE_REDUCING_BITS) as usize];
    let mut i = (1 << MOVE_REDUCING_BITS) / 2;
    while i < BIT_MODEL_TOTAL {
        let mut w = i;
        let mut bit_count = 0;
        let mut j = 0;
        while j < PRICE_SHIFT_BITS {
            w *= w;
            bit_count <<= 1;
            while w >= 1 << 16 {
                w >>= 1;
                bit_count += 1;
            }
            j += 1;
        }
        table[(i >> MOVE_REDUCING_BITS) as usize] = (BIT_MODEL_TOTAL_BITS << PRICE_SHIFT_BITS) - 15 - bit_count;
        i += 1 << MOVE_REDUCING_BITS;
    }
    table
}

#[inline(always)]
pub(crate) fn bit_price(prob: u16, bit: u32) -> u32 {
    price(u32::from(prob) ^ (0u32.wrapping_sub(bit) & (BIT_MODEL_TOTAL - 1)))
}

#[inline(always)]
pub(crate) fn bit_0_price(prob: u16) -> u32 {
    price(u32::from(prob))
}

#[inline(always)]
pub(crate) fn bit_1_price(prob: u16) -> u32 {
    price(u32::from(prob) ^ (BIT_MODEL_TOTAL - 1))
}

/// The price of a zero bit of probability `p` (below `BIT_MODEL_TOTAL`, as every probability
/// is: the mask only lets the compiler see the index fits, without a check and panic site
/// in each of the encoder's many price sums).
#[inline(always)]
fn price(p: u32) -> u32 {
    PRICES[((p & (BIT_MODEL_TOTAL - 1)) >> MOVE_REDUCING_BITS) as usize]
}

/// The price of `symbol` in a bit tree of `bits` levels.
pub(crate) fn bittree_price(probs: &[u16], bits: u32, symbol: u32) -> u32 {
    let mut price = 0;
    let mut symbol = symbol + (1 << bits);
    while symbol != 1 {
        let bit = symbol & 1;
        symbol >>= 1;
        price += bit_price(probs[symbol as usize], bit);
    }
    price
}

/// The price of `symbol` in a reverse bit tree of `bits` levels (`probs[1]` is the root).
pub(crate) fn reverse_price(probs: &[u16], bits: u32, symbol: u32) -> u32 {
    let mut price = 0;
    let mut m = 1usize;
    let mut symbol = symbol;
    for _ in 0..bits {
        let bit = symbol & 1;
        symbol >>= 1;
        price += bit_price(probs[m], bit);
        m = (m << 1) + bit as usize;
    }
    price
}

#[inline(always)]
pub(crate) fn direct_price(bits: u32) -> u32 {
    bits << PRICE_SHIFT_BITS
}

/// The range encoder, writing to `out`.
#[cfg_attr(test, derive(PartialEq))]
pub(crate) struct RangeEncoder {
    low: u64,
    cache_size: u64,
    range: u32,
    cache: u8,
    pub(crate) out: Vec<u8>,
}

impl RangeEncoder {
    pub(crate) fn new() -> Self {
        Self { low: 0, cache_size: 1, range: u32::MAX, cache: 0, out: Vec::new() }
    }

    /// Bytes the encoder will still write for what it has coded (liblzma's `rc_pending`).
    pub(crate) fn pending(&self) -> u64 {
        self.cache_size + 5 - 1
    }

    #[allow(clippy::disallowed_methods)] // one LZMA2 chunk's output: 64 KiB at most, cleared each chunk
    fn shift_low(&mut self) {
        if (self.low as u32) < 0xFF00_0000 || (self.low >> 32) != 0 {
            let carry = (self.low >> 32) as u8;
            let mut byte = self.cache;
            loop {
                self.out.push(byte.wrapping_add(carry));
                byte = 0xFF;
                self.cache_size -= 1;
                if self.cache_size == 0 {
                    break;
                }
            }
            self.cache = ((self.low >> 24) & 0xFF) as u8;
        }
        self.cache_size += 1;
        self.low = (self.low & 0x00FF_FFFF) << 8;
    }

    #[inline(always)]
    fn normalize(&mut self) {
        if self.range < TOP {
            self.shift_low();
            self.range <<= 8;
        }
    }

    #[inline(always)]
    pub(crate) fn bit(&mut self, prob: &mut u16, bit: u32) {
        self.normalize();
        let bound = (self.range >> BIT_MODEL_TOTAL_BITS) * u32::from(*prob);
        if bit == 0 {
            self.range = bound;
            *prob += ((BIT_MODEL_TOTAL - u32::from(*prob)) >> MOVE_BITS) as u16;
        } else {
            self.low += u64::from(bound);
            self.range -= bound;
            *prob -= *prob >> MOVE_BITS;
        }
    }

    pub(crate) fn bittree(&mut self, probs: &mut [u16], bits: u32, symbol: u32) {
        let mut m = 1usize;
        for i in (0..bits).rev() {
            let bit = (symbol >> i) & 1;
            self.bit(&mut probs[m], bit);
            m = (m << 1) + bit as usize;
        }
    }

    pub(crate) fn reverse(&mut self, probs: &mut [u16], bits: u32, symbol: u32) {
        let mut m = 1usize;
        let mut symbol = symbol;
        for _ in 0..bits {
            let bit = symbol & 1;
            symbol >>= 1;
            self.bit(&mut probs[m], bit);
            m = (m << 1) + bit as usize;
        }
    }

    pub(crate) fn direct(&mut self, value: u32, bits: u32) {
        for i in (0..bits).rev() {
            self.normalize();
            self.range >>= 1;
            if (value >> i) & 1 == 1 {
                self.low += u64::from(self.range);
            }
        }
    }

    /// Writes out what is left and starts over (as at the end of an LZMA2 chunk).
    pub(crate) fn flush(&mut self) {
        self.normalize();
        self.range = u32::MAX;
        for _ in 0..5 {
            self.shift_low();
        }
        self.low = 0;
        self.cache_size = 1;
        self.range = u32::MAX;
        self.cache = 0;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn prices_as_liblzma() {
        // The first and last rows of liblzma's generated table.
        assert_eq!(super::PRICES[..8], [128, 103, 91, 84, 78, 73, 69, 66]);
        assert_eq!(super::PRICES[120..], [2, 2, 2, 1, 1, 1, 1, 1]);
    }
}
