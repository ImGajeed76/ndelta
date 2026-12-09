//! A binary adaptive range coder (as LZMA's, with a 32-bit range, but 15-bit probabilities moved a
//! 32nd of the way each time), with helpers for numbers.

use alloc::vec;
use alloc::vec::Vec;

/// Probability of a zero, in 1/2048.
pub(crate) type Prob = u16;
const BITS: u32 = 15;
const HALF: Prob = 1 << (BITS - 1);
const MOVE: u32 = 5;
const TOP: u32 = 1 << 24;

/// The cost of a bit whose probability is `p`, in 1/16 bits, by the top 7 bits of `p` (log2
/// by repeated squaring, as LZMA's price table).
static COSTS: [u8; 128] = costs();

const fn costs() -> [u8; 128] {
    let mut table = [0u8; 128];
    let mut k = 0;
    while k < 128 {
        let mut w: u32 = (k << 4) + 8;
        let mut bits: u32 = 0;
        let mut j = 0;
        while j < 4 {
            w *= w;
            bits <<= 1;
            while w >= 1 << 16 {
                w >>= 1;
                bits += 1;
            }
            j += 1;
        }
        #[allow(clippy::cast_possible_truncation)]
        {
            table[k as usize] = ((11 << 4) - 15 - bits) as u8;
        }
        k += 1;
    }
    table
}

pub(crate) struct Encoder {
    /// Bits coded so far, by their probabilities (research).
    pub(crate) cost: f64,
    low: u64,
    range: u32,
    cache: u8,
    pending: u64,
    out: Vec<u8>,
}

impl Encoder {
    pub(crate) fn new() -> Self {
        Self { cost: 0.0, low: 0, range: u32::MAX, cache: 0, pending: 1, out: Vec::new() }
    }

    #[allow(clippy::disallowed_methods)] // encoder: the coded bytes, fewer than the tokens coded
    fn shift_low(&mut self) {
        if self.low < 0xff00_0000 || self.low >= 1 << 32 {
            #[allow(clippy::cast_possible_truncation)]
            let carry = (self.low >> 32) as u8;
            let mut byte = self.cache;
            loop {
                self.out.push(byte.wrapping_add(carry));
                byte = 0xff;
                self.pending -= 1;
                if self.pending == 0 {
                    break;
                }
            }
            #[allow(clippy::cast_possible_truncation)]
            {
                self.cache = (self.low >> 24) as u8;
            }
        }
        self.pending += 1;
        self.low = (self.low & 0x00ff_ffff) << 8;
    }

    #[inline]
    pub(crate) fn bit(&mut self, p: &mut Prob, bit: bool) {
        let p_bit = if bit { (1 << BITS) - *p } else { *p };
        self.cost += f64::from(COSTS[usize::from(p_bit >> (BITS - 7))]) / 16.0;
        let bound = (self.range >> BITS) * u32::from(*p);
        if bit {
            self.low += u64::from(bound);
            self.range -= bound;
            *p -= *p >> MOVE;
        } else {
            self.range = bound;
            *p += ((1 << BITS) - *p) >> MOVE;
        }
        while self.range < TOP {
            self.range <<= 8;
            self.shift_low();
        }
    }

    /// `count` bits of `value` with probability one half each.
    pub(crate) fn direct(&mut self, value: u32, count: u32) {
        self.cost += f64::from(count);
        for i in (0..count).rev() {
            self.range >>= 1;
            if (value >> i) & 1 == 1 {
                self.low += u64::from(self.range);
            }
            while self.range < TOP {
                self.range <<= 8;
                self.shift_low();
            }
        }
    }

    pub(crate) fn finish(mut self) -> Vec<u8> {
        for _ in 0..5 {
            self.shift_low();
        }
        // The first byte is always the initial cache (zero).
        self.out.remove(0);
        self.out
    }
}

pub(crate) struct Decoder<'a> {
    data: &'a [u8],
    pos: usize,
    range: u32,
    code: u32,
}

impl<'a> Decoder<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        let mut d = Self { data, pos: 0, range: u32::MAX, code: 0 };
        for _ in 0..4 {
            d.code = (d.code << 8) | u32::from(d.next());
        }
        d
    }

    fn next(&mut self) -> u8 {
        let b = self.data.get(self.pos).copied().unwrap_or(0);
        self.pos += 1;
        b
    }

    /// Whether more bytes were read than the data holds (beyond the coder's tail).
    pub(crate) fn overrun(&self) -> bool {
        self.pos > self.data.len() + 4
    }

    /// Whether the stream ended as [`Encoder::finish`] ends one: it flushes the interval's low
    /// end whole (no byte dropped but the first, the initial cache), so the decoder has read
    /// exactly the stream's bytes and its code is 0 (the value read is the low end itself).
    pub(crate) fn ended(&self) -> bool {
        self.pos == self.data.len() && self.code == 0
    }

    #[inline]
    pub(crate) fn bit(&mut self, p: &mut Prob) -> bool {
        let bound = (self.range >> BITS) * u32::from(*p);
        let bit = if self.code < bound {
            self.range = bound;
            *p += ((1 << BITS) - *p) >> MOVE;
            false
        } else {
            self.code -= bound;
            self.range -= bound;
            *p -= *p >> MOVE;
            true
        };
        while self.range < TOP {
            self.range <<= 8;
            self.code = (self.code << 8) | u32::from(self.next());
        }
        bit
    }

    pub(crate) fn direct(&mut self, count: u32) -> u32 {
        let mut v = 0;
        for _ in 0..count {
            self.range >>= 1;
            let bit = self.code >= self.range;
            if bit {
                self.code -= self.range;
            }
            v = (v << 1) | u32::from(bit);
            while self.range < TOP {
                self.range <<= 8;
                self.code = (self.code << 8) | u32::from(self.next());
            }
        }
        v
    }
}

/// A binary tree of probabilities over `bits`-bit symbols.
#[derive(Clone)]
pub(crate) struct Tree {
    probs: Vec<Prob>,
    bits: u32,
}

impl Tree {
    #[allow(clippy::disallowed_methods)] // a model of 2^bits probabilities, bits 16 at most
    pub(crate) fn new(bits: u32) -> Self {
        Self { probs: vec![HALF; 1 << bits], bits }
    }

    pub(crate) fn encode(&mut self, e: &mut Encoder, value: u32) {
        let mut node = 1usize;
        for i in (0..self.bits).rev() {
            let bit = (value >> i) & 1 == 1;
            e.bit(&mut self.probs[node], bit);
            node = node << 1 | usize::from(bit);
        }
    }

    pub(crate) fn decode(&mut self, d: &mut Decoder<'_>) -> u32 {
        let mut node = 1usize;
        for _ in 0..self.bits {
            let bit = d.bit(&mut self.probs[node]);
            node = node << 1 | usize::from(bit);
        }
        #[allow(clippy::cast_possible_truncation)]
        {
            (node - (1 << self.bits)) as u32
        }
    }
}

/// Unsigned numbers: their bit length by a tree, the bits below the top one direct.
#[derive(Clone)]
pub(crate) struct Number {
    length: Tree,
}

impl Number {
    pub(crate) fn new() -> Self {
        Self { length: Tree::new(6) }
    }

    pub(crate) fn encode(&mut self, e: &mut Encoder, value: u32) {
        let n = 32 - value.leading_zeros();
        self.length.encode(e, n);
        if n > 1 {
            e.direct(value & ((1 << (n - 1)) - 1), n - 1);
        }
    }

    pub(crate) fn decode(&mut self, d: &mut Decoder<'_>) -> u32 {
        let n = self.length.decode(d);
        match n {
            0 => 0,
            1 => 1,
            // Only damaged data has more than 32 bits.
            33.. => u32::MAX,
            _ => (1 << (n - 1)) | d.direct(n - 1),
        }
    }
}

pub(crate) const fn prob() -> Prob {
    HALF
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::many_single_char_names)]
    fn bits_and_numbers() {
        let mut e = Encoder::new();
        let (mut p, mut t, mut n) = (prob(), Tree::new(8), Number::new());
        let values: Vec<u32> = (0..5000u32).map(|i| i.wrapping_mul(2_654_435_761) >> (i % 31)).collect();
        for (i, &v) in values.iter().enumerate() {
            e.bit(&mut p, i % 7 == 0);
            t.encode(&mut e, v & 0xff);
            n.encode(&mut e, v);
            e.direct(v & 0x3ff, 10);
        }
        let out = e.finish();
        let mut d = Decoder::new(&out);
        let (mut p, mut t, mut n) = (prob(), Tree::new(8), Number::new());
        for (i, &v) in values.iter().enumerate() {
            assert_eq!(d.bit(&mut p), i % 7 == 0);
            assert_eq!(t.decode(&mut d), v & 0xff);
            assert_eq!(n.decode(&mut d), v);
            assert_eq!(d.direct(10), v & 0x3ff);
        }
        assert!(!d.overrun());
    }
}
