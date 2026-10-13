//! Probability models shared by the encoder and decoder.

use crate::rc::{Decoder, Encoder, PRICE_FRAC, Prob, price};

/// Binary tree over `BITS`-bit symbols.
#[derive(Clone, Debug)]
pub(crate) struct BitTree<const SIZE: usize> {
    probs: [Prob; SIZE],
}

impl<const SIZE: usize> BitTree<SIZE> {
    const BITS: u32 = SIZE.trailing_zeros();

    pub(crate) const fn new() -> Self {
        Self { probs: [0; SIZE] }
    }

    #[inline]
    pub(crate) fn encode(&mut self, enc: &mut Encoder, symbol: usize) {
        let mut node = 1;
        for i in (0..Self::BITS).rev() {
            let bit = (symbol >> i) & 1;
            enc.bit(&mut self.probs[node], bit != 0);
            node = (node << 1) | bit;
        }
    }

    #[inline]
    pub(crate) fn decode(&mut self, dec: &mut Decoder<'_>) -> usize {
        let mut node = 1;
        for _ in 0..Self::BITS {
            node = (node << 1) | usize::from(dec.bit(&mut self.probs[node]));
        }
        node - SIZE
    }

    #[inline]
    pub(crate) fn price(&self, symbol: usize) -> u32 {
        let mut node = 1;
        let mut total = 0;
        for i in (0..Self::BITS).rev() {
            let bit = (symbol >> i) & 1;
            total += price(self.probs[node], bit != 0);
            node = (node << 1) | bit;
        }
        total
    }
}

const SLOTS: usize = 64;
const MODELED_BITS: u32 = 4;

/// Codes an unsigned integer as a modeled bit length followed by its mantissa,
/// whose top `MODELED_BITS` bits are modeled per bit length and the rest sent raw.
#[derive(Clone, Debug)]
pub(crate) struct NumCoder {
    slot: BitTree<SLOTS>,
    mantissa: [BitTree<{ 1 << MODELED_BITS }>; SLOTS],
}

#[inline]
fn split(value: u64) -> (usize, u32, u64) {
    let n = value + 1;
    let slot = 63 - n.leading_zeros();
    (slot as usize, slot, n ^ (1 << slot))
}

impl NumCoder {
    pub(crate) fn new() -> Self {
        Self {
            slot: BitTree::new(),
            mantissa: std::array::from_fn(|_| BitTree::new()),
        }
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn encode(&mut self, enc: &mut Encoder, value: u64) {
        let (slot, bits, mantissa) = split(value);
        self.slot.encode(enc, slot);
        let modeled = bits.min(MODELED_BITS);
        let raw = bits - modeled;
        let top = (mantissa >> raw) as usize;
        let tree = &mut self.mantissa[slot];
        let mut node = 1;
        for i in (0..modeled).rev() {
            let bit = (top >> i) & 1;
            enc.bit(&mut tree.probs[node], bit != 0);
            node = (node << 1) | bit;
        }
        enc.direct(mantissa, raw);
    }

    #[inline]
    pub(crate) fn decode(&mut self, dec: &mut Decoder<'_>) -> u64 {
        let slot = self.slot.decode(dec);
        #[allow(clippy::cast_possible_truncation)]
        let bits = slot as u32;
        let modeled = bits.min(MODELED_BITS);
        let raw = bits - modeled;
        let tree = &mut self.mantissa[slot];
        let mut node = 1usize;
        for _ in 0..modeled {
            node = (node << 1) | usize::from(dec.bit(&mut tree.probs[node]));
        }
        let top = (node ^ (1 << modeled)) as u64;
        let n = (1u64 << bits) | (top << raw) | dec.direct(raw);
        n - 1
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn price(&self, value: u64) -> u32 {
        let (slot, bits, mantissa) = split(value);
        let modeled = bits.min(MODELED_BITS);
        let raw = bits - modeled;
        let top = (mantissa >> raw) as usize;
        let tree = &self.mantissa[slot];
        let mut node = 1;
        let mut total = self.slot.price(slot) + (raw << PRICE_FRAC);
        for i in (0..modeled).rev() {
            let bit = (top >> i) & 1;
            total += price(tree.probs[node], bit != 0);
            node = (node << 1) | bit;
        }
        total
    }
}

const LIT_TABLE: usize = 0x300;

/// Order-1 literal model with an optional "match byte" that steers the first bits.
///
/// Context tables are allocated on first use, so small deltas touch little memory.
#[derive(Debug)]
pub(crate) struct LitCoder {
    slot: [u16; 256],
    probs: Vec<Prob>,
}

impl LitCoder {
    pub(crate) fn new() -> Self {
        Self {
            slot: [0; 256],
            probs: Vec::new(),
        }
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn table(&mut self, prev: u8) -> &mut [Prob] {
        let slot = &mut self.slot[usize::from(prev)];
        if *slot == 0 {
            self.probs.resize(self.probs.len() + LIT_TABLE, 0);
            *slot = (self.probs.len() / LIT_TABLE) as u16;
        }
        let start = (usize::from(*slot) - 1) * LIT_TABLE;
        &mut self.probs[start..start + LIT_TABLE]
    }

    #[inline]
    pub(crate) fn encode(&mut self, enc: &mut Encoder, prev: u8, byte: u8, matched: Option<u8>) {
        let table = self.table(prev);
        let mut node = 1usize;
        let mut matching = matched.map(usize::from);
        for i in (0..8).rev() {
            let bit = (usize::from(byte) >> i) & 1;
            let index = match matching {
                Some(m) => {
                    let mb = (m >> i) & 1;
                    if mb != bit {
                        matching = None;
                    }
                    0x100 + (mb << 8) + node
                }
                None => node,
            };
            enc.bit(&mut table[index], bit != 0);
            node = (node << 1) | bit;
        }
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn decode(&mut self, dec: &mut Decoder<'_>, prev: u8, matched: Option<u8>) -> u8 {
        let table = self.table(prev);
        let mut node = 1usize;
        let mut matching = matched.map(usize::from);
        for i in (0..8).rev() {
            let index = match matching {
                Some(m) => 0x100 + (((m >> i) & 1) << 8) + node,
                None => node,
            };
            let bit = usize::from(dec.bit(&mut table[index]));
            if let Some(m) = matching
                && (m >> i) & 1 != bit
            {
                matching = None;
            }
            node = (node << 1) | bit;
        }
        node as u8
    }

    #[inline]
    pub(crate) fn price(&self, prev: u8, byte: u8, matched: Option<u8>) -> u32 {
        let Some(start) = usize::from(self.slot[usize::from(prev)])
            .checked_sub(1)
            .map(|s| s * LIT_TABLE)
        else {
            return 8 << PRICE_FRAC;
        };
        let table = &self.probs[start..start + LIT_TABLE];
        let mut node = 1usize;
        let mut matching = matched.map(usize::from);
        let mut total = 0;
        for i in (0..8).rev() {
            let bit = (usize::from(byte) >> i) & 1;
            let index = match matching {
                Some(m) => {
                    let mb = (m >> i) & 1;
                    if mb != bit {
                        matching = None;
                    }
                    0x100 + (mb << 8) + node
                }
                None => node,
            };
            total += price(table[index], bit != 0);
            node = (node << 1) | bit;
        }
        total
    }
}
